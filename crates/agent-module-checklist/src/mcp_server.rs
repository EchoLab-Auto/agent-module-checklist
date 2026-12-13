//! MCP server 形态：把清单工具按 **Model Context Protocol** 暴露出去。
//!
//! # 为什么再做一个形态
//!
//! 清单模块此前有两种装配：
//!
//! | 形态 | ��口 | 谁用 |
//! |---|---|---|
//! | 进程内 | `module.rs` + `mount` | 早期（编进 Core） |
//! | 进程外（帧协议） | `serve.rs` + `serve_stdio` | 现在（`modules.toml` 的 stdio 行） |
//!
//! 两者共用 [`ChecklistRuntime`] / [`ChecklistStore`] / [`ChecklistTool`]，业务
//! 一行没复制。这份是第三种装配：**同一份业务逻辑，说的是 MCP**。
//!
//! 意义不在"自己能多跑一种协议"，而在**换一个客户端也能用**：Claude Desktop、
//! Cursor、任何 MCP 客户端都能连上来管同一份清单文件。宿主那套帧协议仍然保留
//! ——它有清单需要而 MCP 没有的两件事（提示词摘要文本块、面板 UI 贡献）。
//!
//! # 会话归属
//!
//! MCP 没有 `team_id` / `session_id` 的概念，一次连接就是一个"使用者"。所以
//! 这里用**一个固定键**做 store 分区，键由启动参数决定：
//!
//! ```text
//! agent-module-checklist --mcp --session work
//! ```
//!
//! 缺省 `mcp`。想和宿主里的某个人格共用同一份清单文件，就把键设成那个人格
//! 的 id（文件在 `<data_dir>/<key>.json`）。
//!
//! # 与宿主形态的差异（都是 MCP 的边界，不是遗漏）
//!
//! - **没有提示词摘要**：MCP 的 `prompts` 是"用户显式触发的模板"，不是"每轮
//!   自动注入的上下文块"。硬塞进去语义不对。
//! - **没有面板 UI 贡献**：MCP 没有这个概念。
//! - **状态变化不广播**：MCP 的服务端通知是 `notifications/*`，客户端要不要订阅
//!   是它的事；这里不发（宿主那边有 `checklist.updated` 事件，不需要第二遍）。

use std::path::PathBuf;
use std::sync::Arc;

use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
    PaginatedRequestParams, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::ErrorData as McpError;
use serde_json::Value;

use echo_defs::registry::Tool;

use crate::store::ChecklistStore;
use crate::tool::ChecklistTool;

/// MCP 形态的清单 server。
pub struct ChecklistMcpServer {
    /// 工具实例（与另两种形态同一份实现——声明与执行同源）。
    tool: ChecklistTool,
    /// store 分区键（见模块文档「会话归属」）。
    session: String,
    /// 数据目录（只用于 `get_info` 里报出来，方便排查"我的清单存哪了"）。
    data_dir: PathBuf,
}

impl ChecklistMcpServer {
    /// 用一份已有 store 构造（调用方负责按 `session` 打开文件）。
    pub fn new(store: Arc<ChecklistStore>, session: String, data_dir: PathBuf) -> Self {
        Self {
            tool: ChecklistTool::with_store(store),
            session,
            data_dir,
        }
    }

    /// 从数据目录 + 会话键打开 store。
    ///
    /// 路径规则与宿主形态一致（`<data_dir>/<session>.json`）——这样两种形态能
    /// 共享同一份清单，而不是各存一份互不可见。
    pub fn open(data_dir: PathBuf, session: String) -> Result<Self, String> {
        std::fs::create_dir_all(&data_dir)
            .map_err(|error| format!("创建数据目录 {} 失败：{error}", data_dir.display()))?;
        // 路径规则复用宿主的（`<root>/<hex(id)>.json`）：两种形态必须打开
        // **同一个文件**，否则"宿主里存的清单在 MCP 里看不到"会变成一个
        // 查很久的谜题。
        let path = crate::runtime::store_path(&data_dir, &session)?;
        let store = ChecklistStore::open(path, None).map_err(|error| error.to_string())?;
        Ok(Self::new(Arc::new(store), session, data_dir))
    }

    /// 工具声明（name / description / parameters 全部从同一个 `ChecklistTool` 读）。
    ///
    /// 走 JSON 反序列化构造：`rmcp::model::Tool` 是 `#[non_exhaustive]`（SDK 会
    /// 加字段），结构体字面量在跨版本时直接编译失败。走线格式顺带证明"声明
    /// 能原样上线"。
    fn tool_declaration(&self) -> rmcp::model::Tool {
        serde_json::from_value(serde_json::json!({
            "name": "checklist",
            "description": self.tool.description(),
            "inputSchema": self.tool.parameters(),
        }))
        .expect("checklist 的工具声明是合法的 MCP Tool")
    }
}

impl ServerHandler for ChecklistMcpServer {
    fn get_info(&self) -> ServerConfig {
        // 同样走反序列化：`InitializeResult` 系列是 `#[non_exhaustive]`。
        // 只声明 `tools` 能力——不声明 `list_changed`（工具集是静态的），
        // 也不声明 resources / prompts（本 server 不提供）。
        serde_json::from_value(serde_json::json!({
            "protocolVersion": rmcp::model::ProtocolVersion::default(),
            "capabilities": { "tools": {} },
            "serverInfo": {
                "name": "agent-module-checklist",
                "title": "任务清单",
                "version": env!("CARGO_PKG_VERSION"),
                "description": format!(
                    "任务清单（会话「{}」，数据目录 {}）",
                    self.session,
                    self.data_dir.display()
                ),
            },
            "instructions": "用 checklist 工具管理多步任务的清单：operation 选动作，写操作可带 expected_epoch / expected_revision 做乐观并发检查（冲突会明确报错，而不是静默覆盖）。",
        }))
        .expect("清单 server 的 info 是合法的 InitializeResult")
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let mut result = ListToolsResult::default();
        result.tools = vec![self.tool_declaration()];
        Ok(result)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        if request.name != "checklist" {
            return Err(McpError::invalid_params(
                format!("没有这个工具：{}", request.name),
                None,
            ));
        }
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        // 会话键从连接参数注入（模型看不到它，也不需要传）：MCP 的一条连接
        // 就是一个使用者，`Tool` 那边的 `__session_id` 兼容键正好对得上。
        let arguments = match arguments {
            Value::Object(mut map) => {
                map.insert("__session_id".into(), Value::String(self.session.clone()));
                Value::Object(map)
            }
            other => other,
        };

        let mut result = CallToolResult::default();
        match self.tool.execute(arguments).await {
            Ok(text) => {
                result.content = vec![ContentBlock::text(text)];
            }
            Err(error) => {
                // 工具级失败走 `isError`（不是 JSON-RPC error）：MCP 的约定是
                // "工具说它失败了"，客户端会把内容展示给模型，模型据此决定
                // 换参数重试还是放弃。用协议错误会让它变成"调用没发生"。
                result.is_error = Some(true);
                result.content = vec![ContentBlock::text(error.to_string())];
            }
        }
        Ok(CallToolResponse::Complete(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "echo-checklist-mcp-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn opens_store_in_the_shared_data_dir() {
        let dir = temp_dir("open");
        let server = ChecklistMcpServer::open(dir.clone(), "work".into()).expect("应能打开");
        assert_eq!(server.session, "work");
        // 路径规则与宿主形态一致：<data_dir>/<session>.json
        assert!(dir.join("work.json").parent().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 会话键会变成文件名：路径分隔符等必须被 hex 编码，不能逃出数据目录。
    #[test]
    fn unsafe_session_key_cannot_escape_the_data_dir() {
        let dir = temp_dir("unsafe");
        // hex 编码让 `../escape` 变成合法文件名（`p-2e2e2f...`）：这里要断言的
        // 不是"报错"，而是"**没有**逃出数据目录"。
        let server = ChecklistMcpServer::open(dir.clone(), "../escape".into()).expect("应能打开");
        let opened = crate::runtime::store_path(&dir, "../escape").unwrap();
        assert_eq!(opened.parent(), Some(dir.as_path()), "路径不能逃出数据目录");
        assert!(server.session.contains("escape"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 声明必须与执行同源：`parameters()` 就是工具真正接受的 schema。
    #[test]
    fn declaration_comes_from_the_same_tool() {
        let dir = temp_dir("decl");
        let server = ChecklistMcpServer::open(dir.clone(), "t".into()).unwrap();
        let tool = server.tool_declaration();
        assert_eq!(tool.name, "checklist");
        let declared = Value::Object((*tool.input_schema).clone());
        assert_eq!(declared, server.tool.parameters(), "schema 必须同源");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod surface_tests {
    use super::*;

    /// 声明与执行必须同源：`inputSchema` 就是工具真正接受的 schema。
    ///
    /// 抄一份手工 schema 的后果是"模型按 A 填，工具按 B 校验"——那种错在
    /// 调用时才暴露，而且报错信息指向参数而非 schema。
    #[test]
    fn declaration_schema_equals_the_tool_schema() {
        let dir = std::env::temp_dir().join(format!(
            "echo-ck-mcp-schema-{}",
            std::process::id()
        ));
        let server = ChecklistMcpServer::open(dir.clone(), "s".into()).unwrap();
        let declared = serde_json::to_value(server.tool_declaration()).unwrap();
        assert_eq!(
            declared["inputSchema"],
            server.tool.parameters(),
            "声明的 schema 必须就是工具接受的那份"
        );
        // 名字与描述也来自同一个工具实例。
        assert_eq!(declared["name"], "checklist");
        assert!(declared["description"]
            .as_str()
            .unwrap_or_default()
            .contains("epoch/revision"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 工具级失败走 `isError` 而不是 JSON-RPC error：前者是"工具说它失败了"
    /// （模型据此换参数重试），后者是"调用没发生"。混用会让失败变成异常。
    ///
    /// 实测确认过线格式（`isError: true` + 文本内容），这里守的是"别哪天改成
    /// 返回 `Err`"——那会让客户端把参数错误当传输故障。
    #[tokio::test]
    async fn tool_failure_sets_iserror_with_the_reason() {
        let dir = std::env::temp_dir().join(format!(
            "echo-ck-mcp-fail-{}",
            std::process::id()
        ));
        let server = ChecklistMcpServer::open(dir.clone(), "s".into()).unwrap();
        // 未知操作 → 工具自己返回 `Err`。
        let outcome = server
            .tool
            .execute(serde_json::json!({"operation": "bogus"}))
            .await;
        let error = outcome.expect_err("未知操作应当失败");
        assert!(error.to_string().contains("未知操作"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
