//! 逐项测试 10 个功能。用 PDFium 把结果画出来，看颜色确认是哪一页。
use image::{DynamicImage, Luma, Rgb, RgbImage, Rgba, RgbaImage};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};
use toolbox::engine::Engine;
use toolbox::{images, pdf};

type Task = Box<dyn FnOnce(&Engine) + Send>;

/// PDFium 每个进程只能加载一次，也不支持多线程。和正式程序一样，都交给同一个线程做。
fn on_engine(f: impl FnOnce(&Engine) + Send + 'static) {
    static QUEUE: OnceLock<Mutex<Sender<Task>>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (tx, rx) = channel::<Task>();
        std::thread::spawn(move || {
            let eng = Engine::new().unwrap();
            rx.into_iter().for_each(|t| t(&eng));
        });
        Mutex::new(tx)
    });
    let (tx, rx) = channel();
    let task: Task = Box::new(move |e| drop(tx.send(catch_unwind(AssertUnwindSafe(|| f(e))))));
    queue.lock().unwrap().send(task).unwrap();
    if let Err(e) = rx.recv().expect("PDFium 线程没有启动") {
        resume_unwind(e);
    }
}

const ALL: &str = "RGBYM";

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(name: &'static str, f: impl FnOnce(&Engine, &Path) + Send + 'static) {
    on_engine(move |e| in_dir(name, |d| f(e, d)));
}

fn in_dir(name: &str, f: impl FnOnce(&Path)) {
    let d = Dir(std::env::temp_dir().join(format!("工具箱 测试_{name}_{}", std::process::id())));
    fs::create_dir_all(&d.0).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut before = Vec::new();
    for e in fs::read_dir(src).unwrap() {
        let p = e.unwrap().path();
        let to = d.0.join(p.file_name().unwrap());
        fs::copy(&p, &to).unwrap();
        before.push((fs::read(&to).unwrap(), to));
    }
    f(&d.0);
    for (data, p) in before {
        assert!(fs::read(&p).unwrap() == data, "原文件被改动：{}", p.display());
    }
    let left = fs::read_dir(&d.0).unwrap().any(|e| e.unwrap().path().extension().is_some_and(|x| x == "part"));
    assert!(!left, "留下了临时文件");
}

fn colors(eng: &Engine, p: &Path) -> String {
    let data = fs::read(p).unwrap();
    (0..eng.page_count(data.clone()))
        .map(|i| {
            let im = eng.render_bytes(data.clone(), i, 120, 120).unwrap();
            let c = im.get_pixel(im.width() / 2, im.height() / 2).0;
            match (c[0] > 128, c[1] > 64, c[2] > 128) {
                (true, false, false) => 'R',
                (false, true, false) => 'G',
                (false, false, true) => 'B',
                (true, true, false) => 'Y',
                (true, false, true) => 'M',
                _ => '?',
            }
        })
        .collect()
}

fn set(v: &[usize]) -> BTreeSet<usize> {
    v.iter().copied().collect()
}

#[test]
fn page_tools() {
    run("页面", |e, d| {
        let f = d.join("base.pdf");
        assert_eq!(colors(e, &f), ALL);
        assert_eq!(colors(e, &pdf::merge(e, &[f.clone(), f.clone()], None).unwrap()), "RGBYMRGBYM");
        assert!(pdf::merge(e, &[f.clone()], None).is_err());

        let parts = pdf::split(e, &f, &pdf::Split::Every(2), None).unwrap();
        assert_eq!(parts.iter().map(|p| colors(e, p)).collect::<Vec<_>>(), ["RG", "BY", "M"]);
        let parts = pdf::split(e, &f, &pdf::Split::Ranges("1-3，5".into()), None).unwrap();
        assert_eq!(parts.iter().map(|p| colors(e, p)).collect::<Vec<_>>(), ["RGB", "M"]);
        for bad in ["0-2", "3-9", "abc", "", "3-1"] {
            assert!(pdf::parse_ranges(bad, 5).is_err(), "{bad}");
        }

        assert_eq!(colors(e, &pdf::extract_pages(e, &f, &set(&[4, 1]), None).unwrap()), "GM");
        let sorted = pdf::reorder(e, &f, &[4, 0, 1, 3, 2], None).unwrap();
        assert_eq!(colors(e, &sorted), "MRGYB");
        assert!(pdf::reorder(e, &f, &[0, 1, 2, 3, 4], None).is_err());
        let doc = pdf::load(e, &sorted).unwrap();
        assert!(doc.catalog().unwrap().has(b"Outlines"), "排序后应保留书签");
    });
}

#[test]
fn delete_removes_content() {
    run("删除", |e, d| {
        let f = d.join("base.pdf");
        let out = pdf::delete_pages(e, &f, &set(&[0, 3]), None).unwrap();
        assert_eq!(colors(e, &out), "GBM");
        let doc = pdf::load(e, &out).unwrap();
        let is_image = |o: &&lopdf::Object| {
            o.as_stream().is_ok_and(|s| s.dict.get(b"Subtype").and_then(|x| x.as_name()).is_ok_and(|x| x == b"Image"))
        };
        assert_eq!(doc.objects.values().filter(is_image).count(), 3, "被删页的图片仍留在文件里");
        assert!(doc.catalog().unwrap().has(b"Outlines"));
        assert!(pdf::delete_pages(e, &f, &set(&[0, 1, 2, 3, 4]), None).is_err());
    });
}

#[test]
fn rotate() {
    run("旋转", |e, d| {
        let angles = |p: &Path| -> Vec<i64> {
            let doc = pdf::load(e, p).unwrap();
            pdf::page_ids(&doc)
                .into_iter()
                .map(|i| pdf::inherited(&doc, i, b"Rotate").and_then(|o| o.as_i64().ok()).unwrap_or(0))
                .collect()
        };
        let a = pdf::rotate(e, &d.join("base.pdf"), &set(&[1]), 90, None).unwrap();
        assert_eq!(angles(&a), [0, 90, 0, 0, 0]);
        let b = pdf::rotate(e, &a, &set(&[]), -90, None).unwrap();
        assert_eq!(angles(&b), [270, 0, 270, 270, 270]);
    });
}

#[test]
fn passwords() {
    run("密码", |e, d| {
        let err = pdf::load(e, &d.join("user_password.pdf")).err().unwrap();
        assert!(err.contains("密码"), "{err}");
        assert!(pdf::repair(e, &d.join("user_password.pdf"), None).err().unwrap().contains("密码"));
        // 只限制编辑、不需要打开密码的文件应能正常处理
        let out = pdf::extract_pages(e, &d.join("owner_password.pdf"), &set(&[2]), None).unwrap();
        assert_eq!(colors(e, &out), "B");
    });
}

#[test]
fn repair() {
    run("修复", |e, d| {
        let (out, n, bad) = pdf::repair(e, &d.join("broken.pdf"), None).unwrap();
        assert_eq!((colors(e, &out).as_str(), n, bad), (ALL, 5, true));
        let (out, n, bad) = pdf::repair(e, &d.join("base.pdf"), None).unwrap();
        assert_eq!((colors(e, &out).as_str(), n, bad), (ALL, 5, false));
        fs::write(d.join("junk.pdf"), b"hello").unwrap();
        assert!(pdf::repair(e, &d.join("junk.pdf"), None).is_err());
    });
}

#[test]
fn images_to_pdf() {
    run("图片转PDF", |e, d| {
        let red = RgbImage::from_pixel(300, 200, Rgb([255, 0, 0]));
        let mut files = Vec::new();
        for ext in ["png", "jpg", "bmp", "webp", "tif", "gif"] {
            let p = d.join(format!("红.{ext}"));
            red.save(&p).unwrap();
            files.push(p);
        }
        let p = d.join("透明.png");
        RgbaImage::from_pixel(50, 50, Rgba([0, 0, 0, 0])).save(&p).unwrap();
        files.push(p);
        let out = images::to_pdf(&files, true, None).unwrap();
        assert_eq!(colors(e, &out), "RRRRRR?");
        let last = e.render_bytes(fs::read(&out).unwrap(), 6, 100, 100).unwrap();
        assert_eq!(last.get_pixel(last.width() / 2, last.height() / 2).0[..3], [255, 255, 255]);

        let g = d.join("16位.tif");
        let ramp = image::ImageBuffer::from_fn(64, 64, |x, _| Luma([1000 + x as u16]));
        DynamicImage::ImageLuma16(ramp).save(&g).unwrap();
        let out = images::to_pdf(&[g], false, None).unwrap();
        let im = e.render_bytes(fs::read(&out).unwrap(), 0, 64, 64).unwrap();
        assert!(im.get_pixel(1, 30).0[0] < 40 && im.get_pixel(62, 30).0[0] > 215);
        fs::write(d.join("坏.png"), b"x").unwrap();
        assert!(images::to_pdf(&[d.join("坏.png")], true, None).is_err());
    });
}

#[test]
fn extract_images() {
    run("提取图片", |e, d| {
        let (dir, ok, bad) = images::extract(e, &d.join("base.pdf"), None).unwrap();
        assert_eq!((ok, bad), (5, 0));
        let im = image::open(dir.join("第1页_1.png")).unwrap().into_rgb8();
        assert_eq!((im.dimensions(), im.get_pixel(9, 9).0), ((200, 300), [255, 0, 0]));
        // 传真压缩的黑白图走 PDFium 兜底
        let (dir, ok, bad) = images::extract(e, &d.join("ccitt.pdf"), None).unwrap();
        assert_eq!((ok, bad), (1, 0));
        let im = image::open(dir.join("第1页_1.png")).unwrap().into_luma8();
        assert_eq!((im.dimensions(), im.get_pixel(200, 100).0[0], im.get_pixel(5, 5).0[0]), ((400, 200), 0, 255));
    });
}

#[test]
fn compress() {
    run("压缩", |e, d| {
        let mut seed = 7u32;
        let im = RgbImage::from_fn(2000, 2800, |x, y| {
            if (400..1600).contains(&x) && (400..2400).contains(&y) {
                return Rgb([0, 0, 255]);
            }
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            Rgb([120 + (seed >> 26) as u8, 120 + (seed >> 25 & 63) as u8, 120])
        });
        im.save(d.join("a.png")).unwrap();
        DynamicImage::ImageRgb8(im).into_luma8().save(d.join("b.png")).unwrap();
        let big = images::to_pdf(&[d.join("a.png"), d.join("b.png")], true, None).unwrap();
        let mut last = u64::MAX;
        for lv in [pdf::Level::Clear, pdf::Level::Balanced, pdf::Level::Small] {
            let (out, before, after) = pdf::compress(e, &big, lv, None).unwrap();
            println!("{lv:?}: {before} -> {after}");
            assert!(after < before && after < last);
            last = after;
            assert!(colors(e, &out.unwrap()).starts_with('B'));
        }
        let (small, _, _) = pdf::compress(e, &big, pdf::Level::Small, None).unwrap();
        let (again, _, _) = pdf::compress(e, &small.unwrap(), pdf::Level::Small, None).unwrap();
        assert!(again.is_none(), "压不动时不应生成文件");
    });
}
