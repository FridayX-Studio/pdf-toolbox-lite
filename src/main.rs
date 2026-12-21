//! 界面。所有 PDF 处理都在一个后台线程里做，窗口不会卡住。
#![windows_subsystem = "windows"]

use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Key, Pos2, Rect, RichText, Sense, Stroke, StrokeKind};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use toolbox::engine::{render, Engine};
use toolbox::pdf::{self, Level, Split as Cut};
use toolbox::{images, Res};

const SIDE: Color32 = Color32::from_rgb(16, 18, 21);
const BG: Color32 = Color32::from_rgb(22, 24, 28);
const CARD: Color32 = Color32::from_rgb(32, 36, 43);
const LINE: Color32 = Color32::from_rgb(50, 56, 66);
const FG: Color32 = Color32::from_rgb(232, 234, 237);
const DIM: Color32 = Color32::from_rgb(154, 163, 174);
const ACC: Color32 = Color32::from_rgb(47, 125, 225);
const SEL: Color32 = Color32::from_rgb(29, 59, 97);
const BAD: Color32 = Color32::from_rgb(255, 138, 128);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Tool {
    Compress,
    ImagesToPdf,
    Merge,
    Split,
    Rotate,
    Delete,
    Extract,
    Sort,
    Images,
    Repair,
}
use Tool::*;

const TOOLS: [Tool; 10] = [Compress, ImagesToPdf, Merge, Split, Rotate, Delete, Extract, Sort, Images, Repair];

impl Tool {
    /// (名称, 说明, 按钮)
    fn text(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Compress => ("压缩 PDF", "压缩文件里的图片。文字和矢量图不受影响。", "开始压缩"),
            ImagesToPdf => ("图片转 PDF", "按列表顺序，把图片合成一个 PDF。", "生成 PDF"),
            Merge => ("合并 PDF", "按列表顺序合并。合并后不保留书签。", "合并"),
            Split => ("分割 PDF", "拆成多个文件。", "分割"),
            Rotate => ("旋转页面", "点选要旋转的页面；一页都不选就旋转全部。", "旋转并保存"),
            Delete => ("删除页面", "点选要删除的页面，按住 Shift 可以连选。", "删除并保存"),
            Extract => ("提取页面", "点选要提取的页面，存成一个新文件。", "提取并保存"),
            Sort => ("页面排序", "拖动页面调整顺序。", "保存新顺序"),
            Images => ("提取图片", "把 PDF 里嵌入的图片导出到文件夹。", "提取图片"),
            Repair => ("修复 PDF", "尝试修复打不开或报错的 PDF。", "开始修复"),
        }
    }

    fn by_page(self) -> bool {
        matches!(self, Split | Rotate | Delete | Extract | Sort)
    }

    fn picks(self) -> bool {
        matches!(self, Rotate | Delete | Extract)
    }
}

// ---------- 后台线程 ----------
/// (结果文件, 显示给用户的话)
type Outcome = Res<(Option<PathBuf>, String)>;
type Job = Box<dyn FnOnce(&Engine) -> Outcome + Send>;

enum Ask {
    Open(u64, PathBuf),
    Thumb(u64, usize, u32),
    Run(Job),
}

enum Reply {
    Opened(u64, Res<usize>),
    Thumb(u64, usize, egui::ColorImage),
    Done(Outcome),
}

fn worker(asks: Receiver<Ask>, replies: Sender<Reply>, ctx: egui::Context) {
    let eng = Engine::new();
    let mut open = None;
    for ask in asks {
        let reply = match (ask, &eng) {
            (Ask::Open(gen, path), Ok(eng)) => {
                // 读进内存再打开，不会锁住用户的文件
                let doc = std::fs::read(&path).map_err(|e| e.to_string()).and_then(|d| eng.open(d));
                let r = match doc {
                    Ok(d) => {
                        let n = d.pages().len() as usize;
                        open = Some(d);
                        Ok(n)
                    }
                    Err(e) => {
                        open = None;
                        let why = if e.contains("Password") { "有打开密码，无法处理。" } else { "打不开，可以先试试“修复 PDF”。" };
                        Err(format!("“{}”{why}", pdf::name(&path)))
                    }
                };
                Reply::Opened(gen, r)
            }
            (Ask::Thumb(gen, page, px), Ok(_)) => {
                let im = open.as_ref().and_then(|d| render(d, page, px, px * 6 / 5).ok());
                let im = im.unwrap_or_else(|| image::RgbaImage::from_pixel(px * 4 / 5, px, image::Rgba([85, 51, 51, 255])));
                let size = [im.width() as usize, im.height() as usize];
                Reply::Thumb(gen, page, egui::ColorImage::from_rgba_unmultiplied(size, im.as_raw()))
            }
            (Ask::Run(job), Ok(eng)) => {
                let r = catch_unwind(AssertUnwindSafe(|| job(eng)));
                Reply::Done(r.unwrap_or_else(|_| Err("这个文件的结构太特殊，处理时出错了。原文件没有改动。".into())))
            }
            (Ask::Open(gen, _), Err(e)) => Reply::Opened(gen, Err(e.clone())),
            (_, Err(e)) => Reply::Done(Err(e.clone())),
        };
        if replies.send(reply).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

fn size_text(n: u64) -> String {
    if n >= 1 << 20 {
        format!("{:.1} MB", n as f64 / 1048576.0)
    } else {
        format!("{} KB", n.div_ceil(1024))
    }
}

/// 逐个处理；一个失败不影响其他。
fn each(files: Vec<PathBuf>, f: impl Fn(&Path) -> Outcome) -> Outcome {
    let (mut first, mut notes, mut errs) = (None, Vec::new(), Vec::new());
    for x in &files {
        match f(x) {
            Ok((out, note)) => {
                first = first.or(out);
                notes.push(note);
            }
            Err(e) => errs.push(e),
        }
    }
    if notes.is_empty() {
        return Err(errs.join("\n"));
    }
    let mut text = if notes.len() == 1 { notes.remove(0) } else { format!("已处理 {} 个文件。", notes.len()) };
    if let Some(e) = errs.first() {
        text += &format!("\n失败 {} 个：{e}", errs.len());
    }
    Ok((first, text))
}

fn saved(out: PathBuf) -> Outcome {
    let text = format!("已保存：{}", pdf::name(&out));
    Ok((Some(out), text))
}

// ---------- 界面 ----------
struct App {
    asks: Sender<Ask>,
    replies: Receiver<Reply>,
    tool: Tool,
    files: HashMap<Tool, Vec<PathBuf>>,
    marked: BTreeSet<usize>,
    doc: Option<PathBuf>,
    opening: Option<PathBuf>,
    gen: u64,
    order: Vec<usize>,
    picked: BTreeSet<usize>,
    anchor: Option<usize>,
    drag: Option<usize>,
    thumbs: HashMap<usize, egui::TextureHandle>,
    asked: HashSet<usize>,
    outdir: Option<PathBuf>,
    level: Level,
    a4: bool,
    by_range: bool,
    every: usize,
    ranges: String,
    angle: i64,
    busy: bool,
    confirm: bool,
    status: (String, bool),
    result: Option<PathBuf>,
}

impl App {
    fn new(cc: &eframe::CreationContext) -> Self {
        style(&cc.egui_ctx);
        let (asks, rx) = channel();
        let (tx, replies) = channel();
        let ctx = cc.egui_ctx.clone();
        std::thread::spawn(move || worker(rx, tx, ctx));
        let mut app = Self {
            asks,
            replies,
            tool: Compress,
            files: HashMap::new(),
            marked: BTreeSet::new(),
            doc: None,
            opening: None,
            gen: 0,
            order: Vec::new(),
            picked: BTreeSet::new(),
            anchor: None,
            drag: None,
            thumbs: HashMap::new(),
            asked: HashSet::new(),
            outdir: None,
            level: Level::Balanced,
            a4: true,
            by_range: false,
            every: 1,
            ranges: String::new(),
            angle: 90,
            busy: false,
            confirm: false,
            status: Default::default(),
            result: None,
        };
        let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).filter(|p| p.is_file()).collect();
        if args.iter().any(|p| is_image(p)) {
            app.tool = ImagesToPdf;
        } else if let Some(p) = args.iter().find(|p| is_pdf(p)) {
            app.open(p.clone());
        }
        app.add(args);
        app
    }

    fn say(&mut self, text: impl Into<String>, bad: bool) {
        self.status = (text.into(), bad);
        self.result = None;
    }

    fn switch(&mut self, t: Tool) {
        self.tool = t;
        self.marked.clear();
        self.picked.clear();
        self.anchor = None;
        self.drag = None;
        self.order = (0..self.order.len()).collect();
        self.say("", false);
    }

    fn add(&mut self, new: Vec<PathBuf>) {
        let want_image = self.tool == ImagesToPdf;
        let total = new.len();
        let good: Vec<_> = new.into_iter().filter(|p| if want_image { is_image(p) } else { is_pdf(p) }).collect();
        if total > 0 && good.is_empty() {
            return self.say(if want_image { "这里只能添加图片。" } else { "这里只能添加 PDF。" }, true);
        }
        if self.tool.by_page() {
            if let Some(p) = good.into_iter().next() {
                self.open(p);
            }
            return;
        }
        let list = self.files.entry(self.tool).or_default();
        for p in good {
            if self.tool == Merge || !list.contains(&p) {
                list.push(p);
            }
        }
    }

    fn open(&mut self, p: PathBuf) {
        self.gen += 1;
        self.opening = Some(p.clone());
        let _ = self.asks.send(Ask::Open(self.gen, p));
    }

    fn choose(&mut self) {
        let mut d = rfd::FileDialog::new();
        d = if self.tool == ImagesToPdf { d.add_filter("图片", &images::EXTS) } else { d.add_filter("PDF 文件", &["pdf"]) };
        let got = if self.tool.by_page() { d.pick_file().map(|f| vec![f]) } else { d.pick_files() };
        self.add(got.unwrap_or_default());
    }

    fn receive(&mut self, ctx: &egui::Context) {
        while let Ok(r) = self.replies.try_recv() {
            match r {
                Reply::Opened(gen, r) if gen == self.gen => {
                    self.thumbs.clear();
                    self.asked.clear();
                    self.picked.clear();
                    self.anchor = None;
                    self.doc = None;
                    self.order.clear();
                    match r {
                        Ok(n) => {
                            self.doc = self.opening.take();
                            self.order = (0..n).collect();
                            self.say("", false);
                        }
                        Err(e) => self.say(e, true),
                    }
                }
                Reply::Thumb(gen, page, im) if gen == self.gen => {
                    self.thumbs.insert(page, ctx.load_texture(format!("p{page}"), im, Default::default()));
                }
                Reply::Done(r) => {
                    self.busy = false;
                    match r {
                        Ok((out, text)) => {
                            self.say(text, false);
                            self.result = out;
                        }
                        Err(e) => self.say(e, true),
                    }
                }
                _ => {}
            }
        }
    }

    fn start(&mut self) {
        let (tool, out) = (self.tool, self.outdir.clone());
        let files = self.files.get(&tool).cloned().unwrap_or_default();
        if !tool.by_page() && files.is_empty() {
            return self.say("请先添加文件。", true);
        }
        let doc = match (&self.doc, tool.by_page()) {
            (Some(d), _) => d.clone(),
            (None, true) => return self.say("请先打开一个 PDF。", true),
            _ => PathBuf::new(),
        };
        let (picked, order, level, a4, angle) = (self.picked.clone(), self.order.clone(), self.level, self.a4, self.angle);
        let how = if self.by_range { Cut::Ranges(self.ranges.clone()) } else { Cut::Every(self.every) };
        let job: Job = Box::new(move |e| {
            let out = out.as_deref();
            match tool {
                Compress => each(files, |f| {
                    let (o, a, b) = pdf::compress(e, f, level, out)?;
                    let text = match o {
                        Some(_) => format!("{} → {}，小了 {}%", size_text(a), size_text(b), 100 - b * 100 / a.max(1)),
                        None => format!("“{}”已经很小，压不动了，没有生成新文件。", pdf::name(f)),
                    };
                    Ok((o, text))
                }),
                Images => each(files, |f| {
                    let (dir, ok, bad) = images::extract(e, f, out)?;
                    let more = if bad > 0 { format!("另有 {bad} 张没能提取。") } else { String::new() };
                    Ok((Some(dir), format!("提取了 {ok} 张图片。{more}")))
                }),
                Repair => each(files, |f| {
                    let (o, n, found) = pdf::repair(e, f, out)?;
                    let text = if found {
                        format!("已修复，找回 {n} 页，请打开检查内容。")
                    } else {
                        format!("没发现损坏，已重新保存，共 {n} 页。")
                    };
                    Ok((Some(o), text))
                }),
                ImagesToPdf => saved(images::to_pdf(&files, a4, out)?),
                Merge => saved(pdf::merge(e, &files, out)?),
                Rotate => saved(pdf::rotate(e, &doc, &picked, angle, out)?),
                Delete => saved(pdf::delete_pages(e, &doc, &picked, out)?),
                Extract => saved(pdf::extract_pages(e, &doc, &picked, out)?),
                Sort => saved(pdf::reorder(e, &doc, &order, out)?),
                Split => {
                    let mut o = pdf::split(e, &doc, &how, out)?;
                    let n = o.len();
                    Ok((Some(o.swap_remove(0)), format!("已保存 {n} 个文件。")))
                }
            }
        });
        self.busy = true;
        self.say("正在处理…", false);
        let _ = self.asks.send(Ask::Run(job));
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(20.0);
        ui.horizontal(|ui| {
            ui.add_space(18.0);
            ui.label(RichText::new("PDF 小工具").size(18.0).strong());
        });
        ui.add_space(12.0);
        ui.spacing_mut().item_spacing.y = 0.0;
        for t in TOOLS {
            let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::click());
            let fill = if t == self.tool { SEL } else if r.hovered() { CARD } else { SIDE };
            ui.painter().rect_filled(rect, 0.0, fill);
            ui.painter().text(rect.left_center() + vec2(18.0, 0.0), Align2::LEFT_CENTER, t.text().0, FontId::proportional(15.0), FG);
            r.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, true, t == self.tool, t.text().0));
            if r.clicked() && !self.busy {
                self.switch(t);
            }
        }
    }

    fn options(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| match self.tool {
            Compress => {
                ui.radio_value(&mut self.level, Level::Clear, "清晰优先");
                ui.radio_value(&mut self.level, Level::Balanced, "均衡");
                ui.radio_value(&mut self.level, Level::Small, "体积最小");
            }
            ImagesToPdf => {
                ui.radio_value(&mut self.a4, true, "每张图放进 A4 页面");
                ui.radio_value(&mut self.a4, false, "页面和图片一样大");
            }
            Rotate => {
                ui.radio_value(&mut self.angle, 90, "向右 90°");
                ui.radio_value(&mut self.angle, -90, "向左 90°");
                ui.radio_value(&mut self.angle, 180, "180°");
            }
            Split => {
                ui.radio_value(&mut self.by_range, false, "每几页一份：");
                if ui.add(egui::DragValue::new(&mut self.every).range(1..=9999)).changed() {
                    self.by_range = false;
                }
                ui.add_space(16.0);
                ui.radio_value(&mut self.by_range, true, "按范围：");
                if ui.add(egui::TextEdit::singleline(&mut self.ranges).hint_text("例如 1-3,4-10").desired_width(200.0)).changed() {
                    self.by_range = true;
                }
            }
            _ => {}
        });
    }

    fn footer(&mut self, ui: &mut egui::Ui) {
        self.options(ui);
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("保存到：").color(DIM));
            ui.label(self.outdir.as_ref().map_or("原文件所在的文件夹".into(), |d| d.display().to_string()));
            if ui.button("更改").clicked() {
                if let Some(d) = rfd::FileDialog::new().pick_folder() {
                    self.outdir = Some(d);
                }
            }
            if self.outdir.is_some() && ui.button("恢复默认").clicked() {
                self.outdir = None;
            }
        });
        ui.add_space(8.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let go = egui::Button::new(RichText::new(self.tool.text().2).size(16.0).strong().color(Color32::WHITE))
                .fill(if self.busy { LINE } else { ACC })
                .min_size(vec2(130.0, 40.0));
            if ui.add_enabled(!self.busy, go).clicked() {
                if self.tool == Delete && self.doc.is_some() && !self.picked.is_empty() {
                    self.confirm = true;
                } else {
                    self.start();
                }
            }
            if let Some(p) = self.result.clone() {
                if ui.add(egui::Button::new("打开所在文件夹").min_size(vec2(0.0, 40.0))).clicked() {
                    reveal(&p);
                }
            }
            if self.busy {
                ui.spinner();
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let (text, bad) = &self.status;
                ui.add(egui::Label::new(RichText::new(text).color(if *bad { BAD } else { DIM })).wrap());
            });
        });
    }

    fn file_list(&mut self, ui: &mut egui::Ui) {
        let tool = self.tool;
        ui.horizontal(|ui| {
            if ui.button("添加文件").clicked() {
                self.choose();
            }
            let list = self.files.entry(tool).or_default();
            let some = !self.marked.is_empty();
            let del = !self.busy && some && ui.input(|i| i.key_pressed(Key::Delete));
            if ui.add_enabled(some, egui::Button::new("移除")).clicked() || del {
                let mut i = 0;
                list.retain(|_| {
                    i += 1;
                    !self.marked.contains(&(i - 1))
                });
                self.marked.clear();
            }
            let up = some && !self.marked.contains(&0);
            if ui.add_enabled(up, egui::Button::new("上移")).clicked() {
                self.marked.iter().for_each(|&i| list.swap(i, i - 1));
                self.marked = self.marked.iter().map(|i| i - 1).collect();
            }
            let down = some && !self.marked.contains(&list.len().saturating_sub(1));
            if ui.add_enabled(down, egui::Button::new("下移")).clicked() {
                self.marked.iter().rev().for_each(|&i| list.swap(i, i + 1));
                self.marked = self.marked.iter().map(|i| i + 1).collect();
            }
            if ui.add_enabled(!list.is_empty(), egui::Button::new("清空")).clicked() {
                list.clear();
                self.marked.clear();
            }
        });
        ui.add_space(6.0);
        let list = self.files.get(&tool).cloned().unwrap_or_default();
        card(ui, |ui| {
            if list.is_empty() {
                ui.centered_and_justified(|ui| ui.label(RichText::new("把文件拖到这里，或点“添加文件”").color(DIM).size(16.0)));
                return;
            }
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                for (i, p) in list.iter().enumerate() {
                    let size = std::fs::metadata(p).map_or("文件不存在".into(), |m| size_text(m.len()));
                    let on = self.marked.contains(&i);
                    let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::click());
                    if on || r.hovered() {
                        ui.painter().rect_filled(rect, 3.0, if on { SEL } else { LINE });
                    }
                    let font = FontId::proportional(14.0);
                    ui.painter().text(rect.right_center() - vec2(10.0, 0.0), Align2::RIGHT_CENTER, size, font.clone(), DIM);
                    let clip = ui.painter().with_clip_rect(rect.with_max_x(rect.right() - 90.0));
                    clip.text(rect.left_center() + vec2(10.0, 0.0), Align2::LEFT_CENTER, pdf::name(p), font, FG);
                    if r.clicked() {
                        let multi = ui.input(|i| i.modifiers.ctrl || i.modifiers.shift);
                        if !multi {
                            self.marked.clear();
                        }
                        if on && multi {
                            self.marked.remove(&i);
                        } else {
                            self.marked.insert(i);
                        }
                    }
                }
            });
        });
    }

    fn page_grid(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.button("打开 PDF").clicked() {
                self.choose();
            }
            if self.tool.picks() && self.doc.is_some() {
                if ui.button("全选").clicked() {
                    self.picked = self.order.iter().copied().collect();
                }
                if ui.button("取消选择").clicked() {
                    self.picked.clear();
                }
            }
            if let Some(d) = &self.doc {
                let n = if self.picked.is_empty() { String::new() } else { format!("，已选 {} 页", self.picked.len()) };
                let text = format!("{}　共 {} 页{n}", pdf::name(d), self.order.len());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(RichText::new(text).color(DIM)).truncate());
                });
            }
        });
        ui.add_space(6.0);
        card(ui, |ui| {
            if self.doc.is_none() {
                ui.centered_and_justified(|ui| ui.label(RichText::new("把 PDF 拖到这里，或点“打开 PDF”").color(DIM).size(16.0)));
                return;
            }
            egui::ScrollArea::vertical().auto_shrink(false).show_viewport(ui, |ui, view| self.cells(ui, view));
        });
    }

    fn cells(&mut self, ui: &mut egui::Ui, view: Rect) {
        const CELL: egui::Vec2 = vec2(140.0, 190.0);
        let width = ui.available_width();
        let cols = ((width / CELL.x) as usize).max(1);
        let rows = self.order.len().div_ceil(cols);
        let (area, _) = ui.allocate_exact_size(vec2(width, rows as f32 * CELL.y), Sense::hover());
        let left = area.left() + (width - cols as f32 * CELL.x) / 2.0;
        let at = |i: usize| pos2(left + (i % cols) as f32 * CELL.x, area.top() + (i / cols) as f32 * CELL.y);
        let slot = |p: Pos2| {
            let c = ((p.x - left) / CELL.x).clamp(0.0, cols as f32 - 1.0) as usize;
            let r = ((p.y - area.top()) / CELL.y).max(0.0) as usize;
            r * cols + c
        };
        let first = (view.top() / CELL.y).max(0.0) as usize * cols;
        let last = (((view.bottom() / CELL.y) as usize + 1) * cols).min(self.order.len());
        let px = (118.0 * ui.ctx().pixels_per_point()) as u32;
        for i in first..last {
            let page = self.order[i];
            let rect = Rect::from_min_size(at(i), CELL).shrink(5.0);
            let sense = match self.tool {
                Sort => Sense::drag(),
                Split => Sense::hover(),
                _ => Sense::click(),
            };
            // 用位置编号而不是页码，拖动过程中控件保持稳定
            let r = ui.interact(rect, ui.id().with(("cell", i)), sense);
            let on = self.picked.contains(&page) || self.drag == Some(i);
            ui.painter().rect(rect, 3.0, if on { SEL } else { CARD }, Stroke::new(2.0_f32, if on { ACC } else { CARD }), StrokeKind::Inside);
            if let Some(t) = self.thumbs.get(&page) {
                let size = t.size_vec2() / ui.ctx().pixels_per_point();
                let at = Rect::from_center_size(rect.center_top() + vec2(0.0, 80.0), size);
                ui.painter().image(t.id(), at, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
            } else if self.asked.insert(page) {
                let _ = self.asks.send(Ask::Thumb(self.gen, page, px));
            }
            let color = if on { FG } else { DIM };
            ui.painter().text(rect.center_bottom() - vec2(0.0, 11.0), Align2::CENTER_CENTER, page + 1, FontId::proportional(13.0), color);
            if self.busy {
                continue;
            }
            if r.clicked() {
                match self.anchor.filter(|_| ui.input(|i| i.modifiers.shift)) {
                    Some(a) => self.picked.extend(&self.order[a.min(i)..=a.max(i)]),
                    None => {
                        if !self.picked.remove(&page) {
                            self.picked.insert(page);
                        }
                        self.anchor = Some(i);
                    }
                }
            }
            if r.drag_started() {
                self.drag = Some(i);
            }
        }
        if !ui.input(|i| i.pointer.primary_down() || i.pointer.primary_released()) {
            self.drag = None;
        }
        if let (Some(from), Some(p)) = (self.drag, ui.input(|i| i.pointer.interact_pos())) {
            let to = slot(p).min(self.order.len() - 1);
            if to != from {
                let page = self.order.remove(from);
                self.order.insert(to, page);
                self.drag = Some(to);
            }
            // 拖到上下边缘时自动滚动
            let clip = ui.clip_rect();
            let dy = if p.y < clip.top() + 30.0 { 12.0 } else if p.y > clip.bottom() - 30.0 { -12.0 } else { 0.0 };
            if dy != 0.0 {
                ui.scroll_with_delta(vec2(0.0, dy));
                ui.ctx().request_repaint();
            }
            if !ui.input(|i| i.pointer.primary_down()) {
                self.drag = None;
            }
        }
    }

    fn confirm_window(&mut self, ctx: &egui::Context) {
        let r = egui::Modal::new(egui::Id::new("confirm")).show(ctx, |ui| {
            ui.set_width(320.0);
            ui.label(RichText::new(format!("删除选中的 {} 页？", self.picked.len())).size(17.0).strong());
            ui.add_space(6.0);
            ui.label("结果会另存为新文件，原文件不会改动。");
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if ui.add(egui::Button::new(RichText::new("删除").color(Color32::WHITE)).fill(ACC)).clicked() {
                    self.confirm = false;
                    self.start();
                }
                if ui.button("取消").clicked() {
                    self.confirm = false;
                }
            });
        });
        if r.should_close() {
            self.confirm = false;
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.receive(ctx);
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        if !dropped.is_empty() && !self.busy {
            self.add(dropped);
        }
        egui::SidePanel::left("side")
            .exact_width(170.0)
            .resizable(false)
            .frame(egui::Frame::new().fill(SIDE))
            .show(ctx, |ui| self.sidebar(ui));
        egui::CentralPanel::default().frame(egui::Frame::new().fill(BG).inner_margin(24.0)).show(ctx, |ui| {
            let (name, desc, _) = self.tool.text();
            ui.label(RichText::new(name).size(24.0).strong());
            ui.label(RichText::new(desc).color(DIM));
            ui.add_space(10.0);
            egui::TopBottomPanel::bottom("foot")
                .frame(egui::Frame::new().inner_margin(egui::Margin { top: 12, ..Default::default() }))
                .show_separator_line(false)
                .show_inside(ui, |ui| self.footer(ui));
            egui::CentralPanel::default().frame(egui::Frame::new()).show_inside(ui, |ui| {
                ui.add_enabled_ui(!self.busy, |ui| if self.tool.by_page() { self.page_grid(ui) } else { self.file_list(ui) });
            });
        });
        if self.confirm {
            self.confirm_window(ctx);
        }
    }
}

fn card(ui: &mut egui::Ui, f: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new().fill(CARD).stroke(Stroke::new(1.0_f32, LINE)).corner_radius(4.0).inner_margin(4.0).show(ui, |ui| {
        ui.set_min_size(ui.available_size());
        f(ui);
    });
}

fn has_ext(p: &Path, exts: &[&str]) -> bool {
    p.extension().is_some_and(|e| exts.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

fn is_image(p: &Path) -> bool {
    has_ext(p, &images::EXTS)
}

fn is_pdf(p: &Path) -> bool {
    has_ext(p, &["pdf"])
}

fn reveal(p: &Path) {
    let mut c = std::process::Command::new("explorer");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.raw_arg(format!("/select,\"{}\"", p.display()));
    }
    #[cfg(not(windows))]
    c.arg(p);
    let _ = c.spawn();
}

/// 使用系统自带的中文字体，程序里不用打包字体文件。
fn style(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let dir = PathBuf::from(std::env::var_os("WINDIR").unwrap_or("C:\\Windows".into())).join("Fonts");
    if let Some(data) = ["msyh.ttc", "msyh.ttf", "simhei.ttf", "simsun.ttc"].iter().find_map(|f| std::fs::read(dir.join(f)).ok()) {
        fonts.font_data.insert("cjk".into(), std::sync::Arc::new(egui::FontData::from_owned(data)));
        for list in fonts.families.values_mut() {
            list.insert(0, "cjk".into());
        }
    }
    ctx.set_fonts(fonts);
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|s| {
        for f in s.text_styles.values_mut() {
            f.size = f.size.max(14.0);
        }
        s.spacing.button_padding = vec2(12.0, 6.0);
        s.spacing.item_spacing = vec2(8.0, 6.0);
        s.spacing.interact_size.y = 31.0;
        s.visuals.override_text_color = Some(FG);
        s.visuals.window_fill = BG;
        s.visuals.panel_fill = BG;
        s.visuals.extreme_bg_color = SIDE;
        s.visuals.selection.bg_fill = ACC;
        s.visuals.widgets.inactive.weak_bg_fill = CARD;
        s.visuals.widgets.inactive.bg_fill = LINE;
        s.visuals.widgets.hovered.weak_bg_fill = LINE;
    });
}

fn main() {
    // 标题栏和任务栏的图标；exe 文件本身的图标在 build.rs 里设置
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon-256.png")).expect("内置图标损坏");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1080.0, 720.0])
            .with_min_inner_size([820.0, 540.0])
            .with_icon(icon),
        ..Default::default()
    };
    let r = eframe::run_native("PDF 小工具", options, Box::new(|cc| Ok(Box::new(App::new(cc)))));
    if let Err(e) = r {
        rfd::MessageDialog::new().set_title("PDF 小工具").set_description(format!("打不开窗口：{e}")).show();
    }
}
