pub mod engine;
pub mod images;
pub mod pdf;

/// 错误信息直接显示给用户，所以用中文字符串就够了。
pub type Res<T> = Result<T, String>;
