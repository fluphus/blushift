//! 元数据刮削模块（R108）。
//!
//! 目前的唯一来源是 **Bangumi（bgm.tv）单源**：
//! - [`bangumi`]：Bangumi API v0 客户端（搜索/条目/曲目/封面）、DTO、NFO/JSON sidecar 生成；
//! - 网络层完全复用 R88/R100 的 `cd::online::http`（[`crate::cd::online::http::get_with_retry_allowed`]、
//!   `post_json_with_retry_allowed`、`HttpGate`、`HostAllowlist`、`RetryPolicy`），不引入第二套 HTTP 栈；
//! - **只在用户搜索/应用时联网**：不后台轮询、不批量、不镜像、不内置数据库。
//!
//! 文件范围约定：`metadata/bangumi.rs` 只依赖 `cd::online` 的公共设施与 `serde`，
//! 不直接依赖 `ureq`（生产/单测传输分别由 `UreqTransport` / `MockTransport` 注入）。
pub mod bangumi;
