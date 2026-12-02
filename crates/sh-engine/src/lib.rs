//! sh-engine：网络与流水线层（扫描 → 站点匹配 → 下载 → 添加下载器）

pub mod cookiecloud;
pub mod downloader;
pub mod error;
pub mod feishu;
pub mod hdarea;
pub mod jackett;
pub mod savept;
pub mod scheduler;
pub mod seeder;
pub mod site_client;
pub mod weekly_report;

pub use cookiecloud::CookieCloudClient;
pub use downloader::{DownloaderClient, DownloaderConn, DownloaderKind};
pub use hdarea::{HdareaMatch, HdareaMatcher};
pub use savept::{DeadMatch, DeadSite};
pub use site_client::{DeadTorrentCache, DownloadReason, SiteClient};
