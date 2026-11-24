//! 统一错误类型：所有模块返回 AppError，业务层用 AppResult。
//! 判定语义：Recoverable（重试/降级可救）vs Fatal（L3 停机人工接管）。
use thiserror::Error;

pub type AppResult<T> = Result<T, AppError>;

/// 硬边界说明：权限拒绝不是瞬时故障，换路径/换工具/改参数重试都无效。
pub const BOUNDARY_NOTE: &str =
    "（硬边界：不是瞬时故障，换路径、换工具或改参数重试都不会成功，需要管理员在配置里放行）";

#[derive(Debug, Error)]
pub enum AppError {
    #[error("config: {0}")]
    Config(String),
    #[error("qq token: {0}")]
    QqToken(String),
    #[error("qq api: {0}")]
    QqApi(String),
    #[error("qq gateway: {0}")]
    QqGateway(String),
    #[error("rate limited: {0}")]
    RateLimited(String),
    #[error("llm http: {0}")]
    LlmHttp(String),
    /// HTTP 状态码 + 说明（协议不匹配时用它决定是否换协议重试）
    #[error("llm http {0}: {1}")]
    LlmStatus(u16, String),
    #[error("llm bad response: {0}")]
    LlmBadResponse(String),
    #[error("llm json parse: {0}")]
    LlmJson(String),
    #[error("tool error: {0}")]
    ToolError(String),
    #[error("tool param: {0}")]
    ParamError(String),
    #[error("tool denied by guard: {0}")]
    GuardDeny(String),
    #[error("db: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("mcp: {0}")]
    Mcp(String),
    #[error("timeout: {0}")]
    Timeout(String),
    #[error("cancelled: {0}")]
    Cancelled(String),
    #[error("budget exhausted: {0}")]
    BudgetExhausted(String),
    #[error("fatal: {0}")]
    Fatal(String),
}

impl AppError {
    /// 带消息的 IO 错误（String 包装为 io::Error，配合 #[from] Io）。
    pub fn io_msg(msg: impl std::fmt::Display) -> AppError {
        AppError::Io(std::io::Error::other(msg.to_string()))
    }

    /// 带上下文的 IO 错误：**保留原始 ErrorKind**（NotFound / IsADirectory / PermissionDenied …），
    /// 让上层 normalize_tool_error 能按 code 区分运行时 IO 故障与参数错误。
    pub fn io_ctx(ctx: impl std::fmt::Display, e: std::io::Error) -> AppError {
        let kind = e.kind();
        AppError::Io(std::io::Error::new(kind, format!("{ctx}: {e}")))
    }

    pub fn is_recoverable(&self) -> bool {
        !matches!(self, AppError::Fatal(_) | AppError::BudgetExhausted(_))
    }

    /// 硬边界拒绝：附「换路径/换工具重试无效」说明，避免模型绕行尝试。
    pub fn boundary(msg: impl std::fmt::Display) -> AppError {
        AppError::GuardDeny(format!("{msg}{BOUNDARY_NOTE}"))
    }

    /// 带消息的数据库错误（保留 #[from] 供 `?` 直接转换 rusqlite::Error）。
    pub fn db(msg: impl std::fmt::Display) -> AppError {
        AppError::Db(rusqlite::Error::InvalidParameterName(msg.to_string()))
    }
}

pub fn other<E: std::fmt::Display>(e: E) -> AppError {
    AppError::Fatal(e.to_string())
}

#[cfg(test)]
mod io_ctx_tests {
    use super::*;
    use std::io::ErrorKind;

    #[test]
    fn io_ctx_preserves_error_kind_and_context() {
        let src = std::io::Error::new(ErrorKind::NotFound, "No such file or directory");
        let e = AppError::io_ctx("读取失败 /tmp/x", src);
        match e {
            AppError::Io(io) => {
                assert_eq!(io.kind(), ErrorKind::NotFound);
                assert!(io.to_string().contains("读取失败 /tmp/x"));
                assert!(io.to_string().contains("No such file"));
            }
            other => panic!("期望 AppError::Io，得到 {other:?}"),
        }
    }
}
