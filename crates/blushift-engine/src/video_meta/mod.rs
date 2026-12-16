//! 影视元数据刮削模块（BD/DVD）。
//!
//! - [`episodes`]：按用户核对的分集映射，在本地 MKV 旁写入 Kodi NFO。
//! - [`tmdb`]：TMDB v3 API Key / v4 Read Access Token 客户端（搜索/详情/海报）、
//!   本机设置（密钥 Windows DPAPI 加密落盘、可清除）、Kodi movie NFO 生成与
//!   NFO + poster sidecar 写盘；
//! - 网络层完全复用 `cd::online::http`（[`crate::cd::online::http::HostAllowlist`]、
//!   `HttpGate`、`RetryPolicy`、`get_with_retry_allowed`），不引入第二套 HTTP 栈；
//! - **只在用户搜索/应用时联网**：不后台轮询、不自动搜索、不批量、不镜像数据库；
//! - 与 CD 已有的 MusicBrainz / iTunes / Discogs 自动刮削完全独立（本模块不改动
//!   任何 CD 相关代码与行为）。
//!
//! 文件范围约定：`video_meta/tmdb.rs` 只依赖 `cd::online` 的公共设施与 `serde`，
//! 不直接依赖 `ureq`（生产/单测传输分别由 `UreqTransport` / `MockTransport` 注入）。
pub mod episodes;
pub mod tmdb;
