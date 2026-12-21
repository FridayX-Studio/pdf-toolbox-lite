//! PDF 里的图片：查找、解码、重新压缩、导出，以及图片转 PDF。
use crate::engine::Engine;
use crate::pdf::{self, deref_dict, inherited, page_ids};
use crate::Res;
use flate2::{write::ZlibEncoder, Compression};
use image::codecs::jpeg::JpegEncoder;
use image::metadata::Orientation;
use image::{imageops, DynamicImage, GrayImage, ImageDecoder, ImageFormat, ImageReader, RgbImage};
use lopdf::{dictionary, Dictionary, Document, Object, ObjectId, Stream};
use std::collections::HashSet;
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

pub const EXTS: [&str; 8] = ["jpg", "jpeg", "png", "bmp", "tif", "tiff", "webp", "gif"];

/// 列出各页用到的图片：(页码, 对象编号)，每张只出现一次。
pub fn find(doc: &Document, pages: &[ObjectId]) -> Vec<(usize, ObjectId)> {
    let (mut seen, mut out) = (HashSet::new(), Vec::new());
    for (n, &p) in pages.iter().enumerate() {
        if let Some(res) = inherited(doc, p, b"Resources") {
            if let Some(d) = deref_dict(doc, &res) {
                walk(doc, d, n + 1, &mut seen, &mut out);
            }
        }
    }
    out
}

fn walk(doc: &Document, res: &Dictionary, page: usize, seen: &mut HashSet<ObjectId>, out: &mut Vec<(usize, ObjectId)>) {
    let Some(xs) = res.get(b"XObject").ok().and_then(|o| deref_dict(doc, o)) else { return };
    for (_, v) in xs.iter() {
        let Ok(id) = v.as_reference() else { continue };
        let Ok(s) = doc.get_object(id).and_then(|o| o.as_stream()) else { continue };
        if !seen.insert(id) {
            continue;
        }
        match s.dict.get(b"Subtype").and_then(|o| o.as_name()) {
            Ok(b"Image") => out.push((page, id)),
            Ok(b"Form") => {
                if let Some(r) = s.dict.get(b"Resources").ok().and_then(|o| deref_dict(doc, o)) {
                    walk(doc, r, page, seen, out);
                }
            }
            _ => {}
        }
    }
}

// ---------- 解码 ----------
enum Space {
    Gray,
    Rgb,
    Palette(Vec<[u8; 3]>),
}

fn space(doc: &Document, o: &Object) -> Option<Space> {
    match doc.dereference(o).ok()?.1 {
        Object::Name(n) => match n.as_slice() {
            b"DeviceGray" | b"CalGray" | b"G" => Some(Space::Gray),
            b"DeviceRGB" | b"CalRGB" | b"RGB" => Some(Space::Rgb),
            _ => None,
        },
        Object::Array(a) => match a.first()?.as_name().ok()? {
            b"CalGray" => Some(Space::Gray),
            b"CalRGB" => Some(Space::Rgb),
            b"ICCBased" => match deref_dict(doc, a.get(1)?)?.get(b"N").ok()?.as_i64().ok()? {
                1 => Some(Space::Gray),
                3 => Some(Space::Rgb),
                _ => None,
            },
            b"Indexed" | b"I" => {
                let table = match doc.dereference(a.get(3)?).ok()?.1 {
                    Object::String(s, _) => s.clone(),
                    Object::Stream(s) => s.get_plain_content().ok()?,
                    _ => return None,
                };
                Some(Space::Palette(match space(doc, a.get(1)?)? {
                    Space::Gray => table.iter().map(|&g| [g; 3]).collect(),
                    Space::Rgb => table.chunks_exact(3).map(|c| [c[0], c[1], c[2]]).collect(),
                    Space::Palette(_) => return None,
                }))
            }
            _ => None,
        },
        _ => None,
    }
}

fn int(doc: &Document, d: &Dictionary, k: &[u8]) -> Option<i64> {
    doc.dereference(d.get(k).ok()?).ok()?.1.as_i64().ok()
}

fn filters(s: &Stream) -> Vec<Vec<u8>> {
    s.filters().map(|f| f.iter().map(|x| x.to_vec()).collect()).unwrap_or_default()
}

/// JPEG 的颜色通道数（从 SOF 段读取）。
fn jpeg_channels(d: &[u8]) -> Option<u8> {
    let mut i = 2;
    while i + 9 < d.len() {
        if d[i] != 0xFF {
            return None;
        }
        let m = d[i + 1];
        if m == 0xFF {
            i += 1;
            continue;
        }
        if matches!(m, 0xC0..=0xCF) && !matches!(m, 0xC4 | 0xC8 | 0xCC) {
            return Some(d[i + 9]);
        }
        i += 2 + u16::from_be_bytes([d[i + 2], d[i + 3]]) as usize;
    }
    None
}

/// 解出 RGB 或灰度图。遇到不认识的格式返回 None，由调用方决定怎么办。
fn decode(doc: &Document, s: &Stream) -> Option<DynamicImage> {
    let stencil = s.dict.get(b"ImageMask").and_then(|o| o.as_bool()).unwrap_or(false);
    if stencil || s.dict.has(b"Decode") {
        return None;
    }
    let names = filters(s);
    if names.len() == 1 && names[0] == b"DCTDecode" {
        if !matches!(jpeg_channels(&s.content)?, 1 | 3) {
            return None;
        }
        return image::load_from_memory_with_format(&s.content, ImageFormat::Jpeg).ok();
    }
    const PLAIN: [&str; 5] = ["FlateDecode", "LZWDecode", "ASCII85Decode", "ASCIIHexDecode", "RunLengthDecode"];
    let plain = names.iter().all(|f| PLAIN.iter().any(|p| p.as_bytes() == f.as_slice()));
    if !plain || int(doc, &s.dict, b"BitsPerComponent")? != 8 {
        return None;
    }
    let (w, h) = (int(doc, &s.dict, b"Width")? as u32, int(doc, &s.dict, b"Height")? as u32);
    let n = w as usize * h as usize;
    let mut data = s.get_plain_content().ok()?;
    match space(doc, s.dict.get(b"ColorSpace").ok()?)? {
        Space::Gray => {
            data.truncate(n);
            GrayImage::from_raw(w, h, data).map(DynamicImage::ImageLuma8)
        }
        Space::Rgb => {
            data.truncate(n * 3);
            RgbImage::from_raw(w, h, data).map(DynamicImage::ImageRgb8)
        }
        Space::Palette(p) => {
            let px = data.iter().take(n).flat_map(|&i| p.get(i as usize).copied().unwrap_or([0; 3])).collect();
            RgbImage::from_raw(w, h, px).map(DynamicImage::ImageRgb8)
        }
    }
}

// ---------- 压缩 ----------
struct Shrunk {
    data: Vec<u8>,
    w: u32,
    h: u32,
    space: Option<&'static str>,
}

/// 重新压缩一张图。处理不了或压不小就保持原样。
pub fn shrink(doc: &mut Document, id: ObjectId, max_side: u32, quality: u8) {
    let Some(new) = shrunk(doc, id, max_side, quality) else { return };
    let Ok(s) = doc.get_object_mut(id).and_then(|o| o.as_stream_mut()) else { return };
    s.dict.remove(b"DecodeParms");
    s.dict.set("Filter", "DCTDecode");
    s.dict.set("Width", new.w as i64);
    s.dict.set("Height", new.h as i64);
    s.dict.set("BitsPerComponent", 8);
    if let Some(cs) = new.space {
        s.dict.set("ColorSpace", cs);
    }
    s.set_content(new.data);
}

fn shrunk(doc: &Document, id: ObjectId, max_side: u32, quality: u8) -> Option<Shrunk> {
    let s = doc.get_object(id).ok()?.as_stream().ok()?;
    let before = s.content.len();
    // 小图不值得压；抠色遮罩和预乘透明会被有损压缩弄坏
    if before < 8192 || matches!(s.dict.get(b"Mask"), Ok(Object::Array(_))) {
        return None;
    }
    if let Ok(m) = s.dict.get(b"SMask") {
        if deref_dict(doc, m).is_some_and(|d| d.has(b"Matte")) {
            return None;
        }
    }
    let mut im = decode(doc, s)?;
    let big = im.width().max(im.height());
    if big > max_side {
        let k = max_side as f64 / big as f64;
        let f = |v: u32| ((v as f64 * k).round() as u32).max(1);
        im = im.resize_exact(f(im.width()), f(im.height()), imageops::FilterType::Lanczos3);
    }
    let gray = matches!(im, DynamicImage::ImageLuma8(_));
    let im = if gray { im } else { DynamicImage::ImageRgb8(im.into_rgb8()) };
    let mut data = Vec::new();
    JpegEncoder::new_with_quality(&mut data, quality).encode_image(&im).ok()?;
    if data.len() * 100 >= before * 95 {
        return None;
    }
    // 通道数没变就保留原来的 ICC 颜色配置
    let same = match s.dict.get(b"ColorSpace").ok().and_then(|o| space(doc, o)) {
        Some(Space::Gray) => gray,
        Some(Space::Rgb) => !gray,
        _ => false,
    };
    let space = (!same).then_some(if gray { "DeviceGray" } else { "DeviceRGB" });
    Some(Shrunk { data, w: im.width(), h: im.height(), space })
}

// ---------- 导出 ----------
/// 返回 (文件夹, 成功张数, 失败张数)
pub fn extract(eng: &Engine, file: &Path, outdir: Option<&Path>) -> Res<(PathBuf, usize, usize)> {
    let doc = pdf::load(eng, file)?;
    let found = find(&doc, &page_ids(&doc));
    if found.is_empty() {
        return Err("这个 PDF 里没有嵌入的图片（矢量图不算图片）。".into());
    }
    let dir = pdf::target(file, outdir, "_图片", "");
    fs::create_dir_all(&dir).map_err(|e| format!("建不了文件夹：{e}"))?;
    let (mut ok, mut bad, mut last, mut n) = (0, 0, 0, 0);
    for (page, id) in found {
        n = if page == last { n + 1 } else { 1 };
        last = page;
        match export(eng, &doc, id, &dir, &format!("第{page}页_{n}")) {
            Some(()) => ok += 1,
            None => bad += 1,
        }
    }
    if ok == 0 {
        let _ = fs::remove_dir(&dir);
        return Err("有图片，但格式不支持，没能提取。".into());
    }
    Ok((dir, ok, bad))
}

fn export(eng: &Engine, doc: &Document, id: ObjectId, dir: &Path, stem: &str) -> Option<()> {
    let s = doc.get_object(id).ok()?.as_stream().ok()?;
    let mask = s.dict.get(b"SMask").ok().and_then(|m| doc.dereference(m).ok()?.1.as_stream().ok());
    let names = filters(s);
    if mask.is_none() && names.len() == 1 {
        // 原样导出，没有画质损失
        let ext = match names[0].as_slice() {
            b"DCTDecode" => Some("jpg"),
            b"JPXDecode" => Some("jp2"),
            _ => None,
        };
        if let Some(ext) = ext {
            return fs::write(dir.join(format!("{stem}.{ext}")), &s.content).ok();
        }
    }
    let alpha = mask.map(|m| decode(doc, m));
    let im = match (decode(doc, s), alpha) {
        (Some(im), None) => im,
        (Some(im), Some(Some(a))) => {
            let mut im = im.into_rgba8();
            let a = a.resize_exact(im.width(), im.height(), imageops::FilterType::Triangle).into_luma8();
            im.pixels_mut().zip(a.pixels()).for_each(|(p, a)| p.0[3] = a.0[0]);
            DynamicImage::ImageRgba8(im)
        }
        _ => draw(eng, doc, id)?,
    };
    im.save_with_format(dir.join(format!("{stem}.png")), ImageFormat::Png).ok()
}

/// 传真压缩、印刷色等少见格式：把图单独放到一页上，让 PDFium 按原像素画出来。
fn draw(eng: &Engine, doc: &Document, id: ObjectId) -> Option<DynamicImage> {
    let d = &doc.get_object(id).ok()?.as_stream().ok()?.dict;
    let (w, h) = (int(doc, d, b"Width")?, int(doc, d, b"Height")?);
    if !(1..=20000).contains(&w) || !(1..=20000).contains(&h) {
        return None;
    }
    let mut one = doc.clone();
    let cmd = format!("q {w} 0 0 {h} 0 0 cm /I Do Q");
    let content = one.add_object(Stream::new(Dictionary::new(), cmd.into_bytes()));
    let page = one.add_object(dictionary! {
        "Type" => "Page",
        "MediaBox" => vec![0.into(), 0.into(), w.into(), h.into()],
        "Resources" => dictionary! { "XObject" => dictionary! { "I" => id } },
        "Contents" => content,
    });
    let root = one.add_object(dictionary! { "Type" => "Catalog" });
    one.trailer.set("Root", root);
    pdf::set_pages(&mut one, &[page]).ok()?;
    one.prune_objects();
    let im = eng.render_bytes(pdf::to_bytes(&mut one).ok()?, 0, w as u32, h as u32).ok()?;
    Some(DynamicImage::ImageRgb8(DynamicImage::ImageRgba8(im).into_rgb8()))
}

// ---------- 图片转 PDF ----------
struct Picture {
    w: u32,
    h: u32,
    gray: bool,
    data: Vec<u8>,
    filter: &'static str,
}

fn read_picture(path: &Path) -> Res<Picture> {
    let bad = |e: String| format!("打不开图片“{}”：{e}", pdf::name(path));
    let raw = fs::read(path).map_err(|e| bad(e.to_string()))?;
    let reader = ImageReader::new(Cursor::new(&raw)).with_guessed_format().map_err(|e| bad(e.to_string()))?;
    let jpeg = reader.format() == Some(ImageFormat::Jpeg);
    let mut dec = reader.into_decoder().map_err(|e| bad(e.to_string()))?;
    let orient = dec.orientation().unwrap_or(Orientation::NoTransforms);
    let (w, h) = dec.dimensions();
    if jpeg && orient == Orientation::NoTransforms {
        // 普通 JPEG 直接放进去，不重新压缩，没有画质损失
        if let Some(n @ (1 | 3)) = jpeg_channels(&raw) {
            drop(dec);
            return Ok(Picture { w, h, gray: n == 1, data: raw, filter: "DCTDecode" });
        }
    }
    let mut im = DynamicImage::from_decoder(dec).map_err(|e| bad(e.to_string()))?;
    im.apply_orientation(orient);
    let im = flatten(im);
    let (w, h, gray) = (im.width(), im.height(), matches!(im, DynamicImage::ImageLuma8(_)));
    let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
    z.write_all(im.as_bytes()).map_err(|e| bad(e.to_string()))?;
    Ok(Picture { w, h, gray, data: z.finish().map_err(|e| bad(e.to_string()))?, filter: "FlateDecode" })
}

/// 统一成 8 位灰度或 RGB；透明部分垫白底。
fn flatten(im: DynamicImage) -> DynamicImage {
    if let DynamicImage::ImageLuma16(g) = &im {
        // 显微镜等 16 位灰度图往往只用了一小段亮度，拉伸后才看得清
        let (lo, hi) = g.pixels().fold((u16::MAX, 0), |(l, h), p| (l.min(p.0[0]), h.max(p.0[0])));
        let range = hi.saturating_sub(lo).max(1) as u32;
        let px = g.pixels().map(|p| ((p.0[0] - lo) as u32 * 255 / range) as u8).collect();
        return DynamicImage::ImageLuma8(GrayImage::from_raw(g.width(), g.height(), px).unwrap_or_default());
    }
    if im.color().has_alpha() {
        let src = im.into_rgba8();
        let mut out = RgbImage::new(src.width(), src.height());
        for (o, p) in out.pixels_mut().zip(src.pixels()) {
            let a = p.0[3] as u32;
            for c in 0..3 {
                o.0[c] = ((p.0[c] as u32 * a + 255 * (255 - a) + 127) / 255) as u8;
            }
        }
        return DynamicImage::ImageRgb8(out);
    }
    if im.color().has_color() {
        DynamicImage::ImageRgb8(im.into_rgb8())
    } else {
        DynamicImage::ImageLuma8(im.into_luma8())
    }
}

pub fn to_pdf(files: &[PathBuf], a4: bool, outdir: Option<&Path>) -> Res<PathBuf> {
    let first = files.first().ok_or("请先添加图片。")?;
    let mut doc = Document::with_version("1.5");
    let root = doc.add_object(dictionary! { "Type" => "Catalog" });
    doc.trailer.set("Root", root);
    let mut pages = Vec::new();
    for f in files {
        let p = read_picture(f)?;
        let (w, h) = (p.w as f32, p.h as f32);
        let (pw, ph, k) = if a4 {
            let (pw, ph) = if w > h { (841.89f32, 595.28f32) } else { (595.28, 841.89) };
            (pw, ph, ((pw - 36.0) / w).min((ph - 36.0) / h))
        } else {
            (w * 0.75, h * 0.75, 0.75) // 按 96 DPI 换算
        };
        let mut s = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => p.w as i64,
                "Height" => p.h as i64,
                "BitsPerComponent" => 8,
                "ColorSpace" => if p.gray { "DeviceGray" } else { "DeviceRGB" },
                "Filter" => p.filter,
            },
            p.data,
        );
        s.allows_compression = false;
        let im = doc.add_object(s);
        let (iw, ih) = (w * k, h * k);
        let cmd = format!("q {iw:.3} 0 0 {ih:.3} {:.3} {:.3} cm /I Do Q", (pw - iw) / 2.0, (ph - ih) / 2.0);
        let content = doc.add_object(Stream::new(Dictionary::new(), cmd.into_bytes()));
        pages.push(doc.add_object(dictionary! {
            "Type" => "Page",
            "MediaBox" => vec![0.into(), 0.into(), pw.into(), ph.into()],
            "Resources" => dictionary! { "XObject" => dictionary! { "I" => im } },
            "Contents" => content,
        }));
    }
    pdf::set_pages(&mut doc, &pages)?;
    let out = pdf::target(first, outdir, if files.len() == 1 { "" } else { "_等图片" }, ".pdf");
    let data = pdf::to_bytes(&mut doc)?;
    pdf::write_file(&out, &data)?;
    Ok(out)
}
