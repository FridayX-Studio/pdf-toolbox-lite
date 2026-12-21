# PDF 小工具

Windows 上的本地 PDF 工具，只做 10 件常用的事：

压缩、图片转 PDF、合并、分割、旋转、删除页面、提取页面、页面排序、提取图片、修复。

- 不联网，没有后台服务，不会开机自启
- 从不修改原文件，结果总是另存为新文件
- 免安装：解压后双击 `pdf-toolbox-lite.exe`（`pdfium.dll` 要放在同一个文件夹）

## 已知限制

- 有打开密码的 PDF 处理不了
- 合并、分割和提取页面后，不保留书签
- 压缩只对图片有效，纯文字的 PDF 基本压不小
- 多页 TIFF 和 GIF 动图只取第一页

## 编译

需要 Rust 和 [pdfium-binaries](https://github.com/bblanchon/pdfium-binaries/releases) 的 `pdfium.dll`。

```
set PDFIUM_DIR=pdfium.dll 所在的文件夹
cargo test --release
cargo build --release
```

推送到 GitHub 后，Actions 会自动编译，在运行记录的 Artifacts 里下载。

## 许可

本项目使用 MIT 许可证。PDFium 由 Chromium 项目开发，使用它自己的许可证，见发布包的 `licenses` 文件夹。
