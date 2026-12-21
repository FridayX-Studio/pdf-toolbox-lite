//! PDFium 的薄封装：画缩略图、兜底解码图片、抢救损坏的文件。
use crate::Res;
use image::RgbaImage;
use pdfium_render::prelude::*;
use std::path::PathBuf;

pub struct Engine {
    pdfium: Pdfium,
}

fn library_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(d) = std::env::var_os("PDFIUM_DIR") {
        dirs.push(PathBuf::from(d));
    }
    if let Some(d) = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.to_path_buf())) {
        dirs.push(d);
    }
    dirs
}

impl Engine {
    /// 只从程序所在的文件夹加载 pdfium.dll，不搜索系统路径。
    pub fn new() -> Res<Self> {
        for dir in library_dirs() {
            let lib = Pdfium::pdfium_platform_library_name_at_path(&dir);
            if let Ok(bindings) = Pdfium::bind_to_library(lib) {
                return Ok(Self { pdfium: Pdfium::new(bindings) });
            }
        }
        Err("找不到 pdfium.dll，请把它和程序放在同一个文件夹。".into())
    }

    pub fn open(&self, data: Vec<u8>) -> Res<PdfDocument<'_>> {
        self.pdfium.load_pdf_from_byte_vec(data, None).map_err(|e| format!("{e:?}"))
    }

    /// 用 PDFium 重新保存一遍，返回 (数据, 页数)。
    pub fn resave(&self, data: Vec<u8>) -> Res<(Vec<u8>, usize)> {
        let doc = self.open(data)?;
        let n = doc.pages().len() as usize;
        if n == 0 {
            return Err("没有页面".into());
        }
        Ok((doc.save_to_bytes().map_err(|e| format!("{e:?}"))?, n))
    }

    pub fn page_count(&self, data: Vec<u8>) -> usize {
        self.open(data).map(|d| d.pages().len() as usize).unwrap_or(0)
    }

    pub fn render_bytes(&self, data: Vec<u8>, page: usize, max_w: u32, max_h: u32) -> Res<RgbaImage> {
        render(&self.open(data)?, page, max_w, max_h)
    }
}

pub fn render(doc: &PdfDocument, page: usize, max_w: u32, max_h: u32) -> Res<RgbaImage> {
    let err = |e: PdfiumError| format!("{e:?}");
    let p = doc.pages().get(page.try_into().map_err(|_| "页码太大")?).map_err(err)?;
    let (w, h) = (p.width().value.max(1.0), p.height().value.max(1.0));
    let k = (max_w as f32 / w).min(max_h as f32 / h);
    let (tw, th) = ((w * k).round().max(1.0), (h * k).round().max(1.0));
    let bmp = p
        .render_with_config(&PdfRenderConfig::new().set_target_size(tw as i32, th as i32))
        .map_err(err)?;
    let (w, h) = (bmp.width() as u32, bmp.height() as u32);
    RgbaImage::from_raw(w, h, bmp.as_rgba_bytes()).ok_or_else(|| "渲染失败".into())
}
