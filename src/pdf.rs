//! 页面操作、压缩与修复。原文件从不被修改，结果总是写到新文件。
use crate::engine::Engine;
use crate::images;
use crate::Res;
use lopdf::{dictionary, Dictionary, Document, Object, ObjectId, SaveOptions};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

pub fn name(p: &Path) -> String {
    p.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// 已存在就在后面加 (2)、(3)…，从不覆盖。
fn unique(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let mut p = dir.join(format!("{stem}{ext}"));
    let mut n = 2;
    while p.exists() {
        p = dir.join(format!("{stem} ({n}){ext}"));
        n += 1;
    }
    p
}

pub fn target(src: &Path, outdir: Option<&Path>, suffix: &str, ext: &str) -> PathBuf {
    let dir = outdir.or(src.parent()).unwrap_or(Path::new("."));
    let stem = src.file_stem().unwrap_or_default().to_string_lossy();
    unique(dir, &format!("{stem}{suffix}"), ext)
}

/// 先写临时文件再改名，中途出错不会留下半个 PDF。
pub fn write_file(out: &Path, data: &[u8]) -> Res<()> {
    let tmp = out.with_file_name(format!("{}.part", name(out)));
    fs::write(&tmp, data).and_then(|_| fs::rename(&tmp, out)).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("保存失败：{e}")
    })
}

pub fn to_bytes(doc: &mut Document) -> Res<Vec<u8>> {
    let mut buf = Vec::new();
    let opts = SaveOptions::builder().use_object_streams(true).use_xref_streams(true).build();
    doc.save_with_options(&mut buf, opts).map_err(|e| format!("保存失败：{e}"))?;
    Ok(buf)
}

fn save(doc: &mut Document, out: PathBuf) -> Res<PathBuf> {
    doc.compress();
    write_file(&out, &to_bytes(doc)?)?;
    Ok(out)
}

enum LoadError {
    Password,
    Broken,
}

fn parse(data: &[u8]) -> Result<Document, LoadError> {
    let encrypted = data.windows(8).any(|w| w == b"/Encrypt");
    let fail = || if encrypted { LoadError::Password } else { LoadError::Broken };
    let mut doc = Document::load_mem(data).map_err(|_| fail())?;
    if doc.is_encrypted() {
        doc.decrypt("").map_err(|_| LoadError::Password)?;
    }
    doc.trailer.remove(b"Encrypt");
    doc.encryption_state = None;
    if doc.get_pages().is_empty() {
        return Err(fail());
    }
    Ok(doc)
}

pub fn load(eng: &Engine, path: &Path) -> Res<Document> {
    let data = fs::read(path).map_err(|e| format!("读不了“{}”：{e}", name(path)))?;
    match parse(&data) {
        Ok(d) => Ok(d),
        Err(LoadError::Password) => Err(format!("“{}”有打开密码，无法处理。", name(path))),
        Err(LoadError::Broken) => eng
            .resave(data)
            .ok()
            .and_then(|(d, _)| parse(&d).ok())
            .ok_or_else(|| format!("打不开“{}”，可以先试试“修复 PDF”。", name(path))),
    }
}

/// 把 "1-3, 5, 8-" 解析成页码下标分组。
pub fn parse_ranges(text: &str, total: usize) -> Res<Vec<Vec<usize>>> {
    let mut groups = Vec::new();
    for part in text.split([',', '，', ';', '；', ' ']).filter(|s| !s.is_empty()) {
        let num = |s: &str| {
            s.parse::<usize>().map_err(|_| format!("看不懂页码“{part}”，请写成 1-3,5,8-10 这样。"))
        };
        let (a, b) = match part.split_once(['-', '–', '~']) {
            Some((a, "")) => (num(a)?, total),
            Some((a, b)) => (num(a)?, num(b)?),
            None => (num(part)?, num(part)?),
        };
        if a < 1 || a > b || b > total {
            return Err(format!("页码“{part}”超出范围，这个文件共 {total} 页。"));
        }
        groups.push((a - 1..b).collect());
    }
    if groups.is_empty() {
        return Err("请填写页码范围。".into());
    }
    Ok(groups)
}

// ---------- 页面树 ----------
pub fn page_ids(doc: &Document) -> Vec<ObjectId> {
    doc.get_pages().into_values().collect()
}

/// 查找页面属性，自己没有就沿 Parent 往上找。
pub fn inherited(doc: &Document, page: ObjectId, key: &[u8]) -> Option<Object> {
    let mut cur = page;
    for _ in 0..64 {
        let d = doc.get_dictionary(cur).ok()?;
        if let Ok(v) = d.get(key) {
            return Some(v.clone());
        }
        cur = d.get(b"Parent").ok()?.as_reference().ok()?;
    }
    None
}

/// 用给定的页面重建一个平的页面树。
pub fn set_pages(doc: &mut Document, pages: &[ObjectId]) -> Res<()> {
    const KEYS: [&str; 4] = ["Resources", "MediaBox", "CropBox", "Rotate"];
    let err = |e: lopdf::Error| format!("页面结构有问题：{e}");
    let mut attrs = Vec::new();
    for &p in pages {
        for k in KEYS {
            if let Some(v) = inherited(doc, p, k.as_bytes()) {
                attrs.push((p, k, v));
            }
        }
    }
    let root = doc.add_object(dictionary! {
        "Type" => "Pages",
        "Kids" => pages.iter().map(|&p| Object::Reference(p)).collect::<Vec<_>>(),
        "Count" => pages.len() as i64,
    });
    for (p, k, v) in attrs {
        doc.get_dictionary_mut(p).map_err(err)?.set(k, v);
    }
    for &p in pages {
        doc.get_dictionary_mut(p).map_err(err)?.set("Parent", root);
    }
    doc.catalog_mut().map_err(err)?.set("Pages", root);
    Ok(())
}

fn drop_catalog(doc: &mut Document, keys: &[&str]) {
    if let Ok(c) = doc.catalog_mut() {
        for k in keys {
            c.remove(k.as_bytes());
        }
    }
}

const NAVIGATION: [&str; 4] = ["Outlines", "Names", "Dests", "Threads"];
const PAGE_BOUND: [&str; 4] = ["PageLabels", "StructTreeRoot", "MarkInfo", "OpenAction"];

/// 只留下选中的页，其他页的内容彻底清掉，不会藏在新文件里。
fn keep(doc: &mut Document, keep: &[usize], bookmarks: bool) -> Res<()> {
    let ids = page_ids(doc);
    let kept: Vec<ObjectId> = keep.iter().map(|&i| ids[i]).collect();
    set_pages(doc, &kept)?;
    for id in ids.into_iter().filter(|i| !kept.contains(i)) {
        // 书签或链接可能仍指向这一页，所以留个空壳
        doc.objects.insert(id, Object::Dictionary(dictionary! { "Type" => "Page" }));
    }
    drop_catalog(doc, &PAGE_BOUND);
    if !bookmarks {
        drop_catalog(doc, &NAVIGATION);
    }
    doc.prune_objects();
    Ok(())
}

// ---------- 整理 ----------
pub fn merge(eng: &Engine, files: &[PathBuf], outdir: Option<&Path>) -> Res<PathBuf> {
    if files.len() < 2 {
        return Err("合并至少需要两个 PDF。".into());
    }
    let mut dst = load(eng, &files[0])?;
    let mut pages = page_ids(&dst);
    let top = |d: &Document| d.objects.keys().map(|k| k.0).max().unwrap_or(0).max(d.max_id);
    for f in &files[1..] {
        let mut src = load(eng, f)?;
        src.renumber_objects_with(top(&dst) + 1);
        pages.extend(page_ids(&src));
        dst.max_id = top(&src).max(top(&dst));
        dst.objects.extend(src.objects);
    }
    set_pages(&mut dst, &pages)?;
    drop_catalog(&mut dst, &PAGE_BOUND);
    drop_catalog(&mut dst, &NAVIGATION);
    dst.prune_objects();
    save(&mut dst, target(&files[0], outdir, "_合并", ".pdf"))
}

pub enum Split {
    Every(usize),
    Ranges(String),
}

pub fn split(eng: &Engine, file: &Path, how: &Split, outdir: Option<&Path>) -> Res<Vec<PathBuf>> {
    let doc = load(eng, file)?;
    let total = page_ids(&doc).len();
    let groups: Vec<Vec<usize>> = match how {
        Split::Every(0) => return Err("每份页数至少是 1。".into()),
        Split::Every(n) => (0..total).step_by(*n).map(|i| (i..(i + n).min(total)).collect()).collect(),
        Split::Ranges(t) => parse_ranges(t, total)?,
    };
    let w = total.to_string().len();
    let mut outs = Vec::new();
    for g in &groups {
        let (a, b) = (g[0] + 1, g[g.len() - 1] + 1);
        let label = if a == b { format!("_{a:0w$}") } else { format!("_{a:0w$}-{b:0w$}") };
        let mut part = doc.clone();
        keep(&mut part, g, false)?;
        outs.push(save(&mut part, target(file, outdir, &label, ".pdf"))?);
    }
    Ok(outs)
}

fn check(doc: &Document, pages: &BTreeSet<usize>) -> Res<()> {
    match pages.last() {
        Some(&m) if m >= page_ids(doc).len() => Err("文件的页数变了，请重新打开。".into()),
        _ => Ok(()),
    }
}

pub fn extract_pages(eng: &Engine, file: &Path, pages: &BTreeSet<usize>, outdir: Option<&Path>) -> Res<PathBuf> {
    if pages.is_empty() {
        return Err("请先选中要提取的页面。".into());
    }
    let mut doc = load(eng, file)?;
    check(&doc, pages)?;
    keep(&mut doc, &pages.iter().copied().collect::<Vec<_>>(), false)?;
    save(&mut doc, target(file, outdir, "_提取", ".pdf"))
}

pub fn delete_pages(eng: &Engine, file: &Path, pages: &BTreeSet<usize>, outdir: Option<&Path>) -> Res<PathBuf> {
    if pages.is_empty() {
        return Err("请先选中要删除的页面。".into());
    }
    let mut doc = load(eng, file)?;
    check(&doc, pages)?;
    let left: Vec<usize> = (0..page_ids(&doc).len()).filter(|i| !pages.contains(i)).collect();
    if left.is_empty() {
        return Err("不能把所有页面都删掉。".into());
    }
    keep(&mut doc, &left, true)?;
    save(&mut doc, target(file, outdir, "_删页", ".pdf"))
}

/// pages 为空时旋转全部页面。
pub fn rotate(eng: &Engine, file: &Path, pages: &BTreeSet<usize>, angle: i64, outdir: Option<&Path>) -> Res<PathBuf> {
    let mut doc = load(eng, file)?;
    check(&doc, pages)?;
    for (i, id) in page_ids(&doc).into_iter().enumerate() {
        if pages.is_empty() || pages.contains(&i) {
            let old = inherited(&doc, id, b"Rotate").and_then(|o| o.as_i64().ok()).unwrap_or(0);
            let d = doc.get_dictionary_mut(id).map_err(|e| e.to_string())?;
            d.set("Rotate", (old + angle).rem_euclid(360));
        }
    }
    save(&mut doc, target(file, outdir, "_旋转", ".pdf"))
}

pub fn reorder(eng: &Engine, file: &Path, order: &[usize], outdir: Option<&Path>) -> Res<PathBuf> {
    let mut doc = load(eng, file)?;
    let ids = page_ids(&doc);
    let mut sorted = order.to_vec();
    sorted.sort_unstable();
    if sorted != (0..ids.len()).collect::<Vec<_>>() {
        return Err("文件的页数变了，请重新打开。".into());
    }
    if order == sorted {
        return Err("页面顺序没有变化。".into());
    }
    set_pages(&mut doc, &order.iter().map(|&i| ids[i]).collect::<Vec<_>>())?;
    drop_catalog(&mut doc, &["PageLabels"]);
    doc.prune_objects();
    save(&mut doc, target(file, outdir, "_排序", ".pdf"))
}

// ---------- 压缩与修复 ----------
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Level {
    Clear,
    Balanced,
    Small,
}

impl Level {
    /// (最高 DPI, JPEG 质量)
    fn params(self) -> (f32, u8) {
        match self {
            Level::Clear => (220.0, 85),
            Level::Balanced => (150.0, 75),
            Level::Small => (100.0, 55),
        }
    }
}

/// 返回 (输出文件, 原大小, 新大小)。压不动时不生成文件。
pub fn compress(eng: &Engine, file: &Path, level: Level, outdir: Option<&Path>) -> Res<(Option<PathBuf>, u64, u64)> {
    let before = fs::metadata(file).map_err(|e| e.to_string())?.len();
    let mut doc = load(eng, file)?;
    let (dpi, quality) = level.params();
    let ids = page_ids(&doc);
    // 图片最多铺满整页，所以按最大页面的边长限制像素
    let side = ids.iter().filter_map(|&p| page_side(&doc, p)).fold(0.0, f32::max);
    let side = if side > 0.0 { side } else { 842.0 };
    for (_, id) in images::find(&doc, &ids) {
        images::shrink(&mut doc, id, (side / 72.0 * dpi) as u32, quality);
    }
    doc.prune_objects();
    doc.compress();
    let data = to_bytes(&mut doc)?;
    if data.len() as u64 >= before {
        return Ok((None, before, before));
    }
    let out = target(file, outdir, "_压缩", ".pdf");
    write_file(&out, &data)?;
    Ok((Some(out), before, data.len() as u64))
}

fn page_side(doc: &Document, page: ObjectId) -> Option<f32> {
    let b = inherited(doc, page, b"MediaBox")?;
    let b = doc.dereference(&b).ok()?.1.as_array().ok()?;
    let v: Vec<f32> = b.iter().filter_map(|o| doc.dereference(o).ok()?.1.as_float().ok()).collect();
    (v.len() == 4).then(|| (v[2] - v[0]).abs().max((v[3] - v[1]).abs()))
}

/// 返回 (输出文件, 页数, 是否发现问题)
pub fn repair(eng: &Engine, file: &Path, outdir: Option<&Path>) -> Res<(PathBuf, usize, bool)> {
    let data = fs::read(file).map_err(|e| format!("读不了“{}”：{e}", name(file)))?;
    let out = target(file, outdir, "_修复", ".pdf");
    let parsed = match parse(&data) {
        Err(LoadError::Password) => return Err(format!("“{}”有打开密码，无法处理。", name(file))),
        Err(LoadError::Broken) => None,
        Ok(d) => Some(d),
    };
    // 两个引擎里，谁找回的页多就用谁的
    let other = eng.page_count(data.clone());
    if let Some(mut doc) = parsed {
        let n = page_ids(&doc).len();
        if n >= other {
            let bad = doc.xref_recovery.is_some() || other != n;
            return Ok((save(&mut doc, out)?, n, bad));
        }
    }
    let (fixed, n) = eng.resave(data).map_err(|_| format!("“{}”损坏太严重，修复不了。", name(file)))?;
    write_file(&out, &fixed)?;
    Ok((out, n, true))
}

pub fn deref_dict<'a>(doc: &'a Document, o: &'a Object) -> Option<&'a Dictionary> {
    match doc.dereference(o).ok()?.1 {
        Object::Dictionary(d) => Some(d),
        Object::Stream(s) => Some(&s.dict),
        _ => None,
    }
}
