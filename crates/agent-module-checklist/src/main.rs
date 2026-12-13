//! `agent-module-checklist` —— 清单模块的**独立产物**入口。
//!
//! 宿主经 `modules.toml` 的 `kind = "stdio"` 条目拉起它：
//!
//! ```toml
//! [[module]]
//! id = "checklist"
//! kind = "stdio"
//! name = "agent-module-checklist"
//! command = "/home/me/.local/libexec/echo-agent-core/modules/agent-module-checklist/agent-module-checklist"
//! enabled = true
//!
//! [module.config]
//! data_dir = "/home/me/.local/share/echo-agent-core/checklists"
//! ```
//!
//! 数据目录也可以先用环境变量给（宿主没配 `data_dir` 时的兜底）：
//!
//! ```text
//! ECHO_CHECKLIST_DATA_DIR=/path/to/checklists agent-module-checklist
//! ```
//!
//! 退出码约定由 SDK 决定：0 = 正常排空 / 收到 `Dispose`，非 0 = 协议或
//! 模块自身出错（宿主按崩溃处理并重启）。

use std::path::PathBuf;

use agent_module_checklist::mcp_server::ChecklistMcpServer;
use agent_module_checklist::serve::ChecklistModule;
use echo_module_sdk::serve_stdio;

/// 宿主没配 `data_dir` 时的兜底目录（相对当前工作目录）。
const DEFAULT_DATA_SUBDIR: &str = "checklists";

fn resolve_data_dir() -> PathBuf {
    // 优先级：环境变量 > 工作目录下的 checklists/。
    //
    // 为什么环境变量在最前：`Hello.config` 要握手之后才到，而模块可能在
    // 那之前就收到了调用——数据目录必须在启动瞬间就确定下来。宿主要指定
    // 位置时，`[module.env]` 是最直接的通道（`modules.toml` 本来就支持）。
    if let Some(dir) = std::env::var_os("ECHO_CHECKLIST_DATA_DIR") {
        let dir = PathBuf::from(dir);
        if !dir.as_os_str().is_empty() {
            return dir;
        }
    }
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(DEFAULT_DATA_SUBDIR)
}

/// 命令行里的 `--mcp`：走 MCP server 形态而不是宿主帧协议。
///
/// 为什么用启动参数而不是两个二进制：两种形态共用 store / tool / 模型代码，
/// 拆成两个二进制会让"我改的是哪一份"变成一个必须回答的问题。参数切换让
/// **只可能有一份实现**。
struct McpArgs {
    session: String,
}

/// 解析 `--mcp [--session <key>]`；返回 `None` = 不是 MCP 模式。
fn parse_mcp_args() -> Option<McpArgs> {
    let mut args = std::env::args().skip(1);
    let mut mcp = false;
    let mut session = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--mcp" => mcp = true,
            "--session" => session = args.next(),
            // 未知参数直接忽略：宿主给的 `--stdio` 之类标志不该让模块起不来。
            _ => {}
        }
    }
    if !mcp {
        return None;
    }
    let session = session
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "mcp".to_string());
    Some(McpArgs { session })
}

#[tokio::main]
async fn main() {
    // 日志走 stderr：stdout 是协议帧的独占通道，混进去就是帧损坏。
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let data_dir = resolve_data_dir();

    // MCP 形态：一个独立的 server，说的是 MCP（给 Claude Desktop / Cursor 之类
    // 的客户端用），而不是宿主的帧协议。同一份清单文件、同一份工具实现。
    if let Some(args) = parse_mcp_args() {
        tracing::info!(
            data_dir = %data_dir.display(),
            session = %args.session,
            "checklist MCP server starting"
        );
        let server = match ChecklistMcpServer::open(data_dir, args.session) {
            Ok(server) => server,
            Err(error) => {
                // 打不开就别假装能服务：客户端应该得到一个明确的失败，而不是
                // 一个"工具在但每次调用都报错"的 server。
                tracing::error!(%error, "清单数据目录不可用");
                std::process::exit(1);
            }
        };
        let service = match rmcp::serve_server(server, rmcp::transport::stdio()).await {
            Ok(service) => service,
            Err(error) => {
                tracing::error!(%error, "MCP 初始化失败");
                std::process::exit(1);
            }
        };
        // `waiting()` 等到客户端断开或收到关闭；返回即退出。
        match service.waiting().await {
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "MCP 连接异常结束"),
        }
        return;
    }

    tracing::info!(data_dir = %data_dir.display(), "checklist module starting (standalone)");

    if let Err(error) = serve_stdio(ChecklistModule::new(data_dir)).await {
        tracing::error!(%error, "checklist module exited with an error");
        std::process::exit(1);
    }
}
