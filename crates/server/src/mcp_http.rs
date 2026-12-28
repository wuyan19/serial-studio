//! /mcp 的 rmcp 传输壳（Streamable HTTP）。
//!
//! rmcp 的 [`StreamableHttpService`] 是 tower 服务，直接 `route_service` 嵌进 axum
//! 0.7 路由（rmcp 3.x 的 HTTP 服务端不绑 axum，见 docs/rmcp-migration-design.md）。
//! 本模块只做 rmcp 类型化模型与 mcp.rs JSON 面的边界转换：工具/别名/prompt/
//! 错误文案的全部语义在 mcp.rs——这里不应出现任何工具逻辑。
//!
//! 会话身份：rmcp 签发 `Mcp-Session-Id`（initialize 自动回签），即 JSON 面的 token；
//! handler 经请求扩展里的 `http::request::Parts` 读回头值作 principal 兜底
//! （参数 token 优先，与 JSON 面解析契约同构）。

use crate::AppState;
use rmcp::{
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, CustomRequest, CustomResult,
        ErrorCode, GetPromptRequestParams, GetPromptResponse, GetPromptResult, Implementation,
        ListPromptsResult, ListToolsResult, PaginatedRequestParams, PromptsCapability,
        ProtocolVersion, ServerCapabilities, ServerConfig, Tool, ToolsCapability,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    },
    ErrorData as McpError, RoleServer, ServerHandler,
};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::sync::Arc;

/// 构造 /mcp 的 rmcp Streamable HTTP 服务（tower，可 route_service 嵌 axum 路由）。
/// legacy 会话模式（默认开）承载租约/端口持有的会话语义；`disable_allowed_hosts`
/// 对齐现状——本产品监听 LAN，不做 Host 校验（rmcp 默认只认 loopback）。
pub(crate) fn streamable_http(
    state: AppState,
) -> StreamableHttpService<McpService, LocalSessionManager> {
    let config = StreamableHttpServerConfig::default().disable_allowed_hosts();
    let session_manager = Arc::new(LocalSessionManager::default());
    StreamableHttpService::new(
        move || {
            Ok(McpService {
                state: state.clone(),
                token: Default::default(),
            })
        },
        session_manager,
        config,
    )
}

#[derive(Clone, Copy)]
pub(crate) struct PolicyRevision(pub u64);

/// 每个会话一个服务。仅实际执行工具的实例需要回收业务资源。
pub(crate) struct McpService {
    state: AppState,
    token: std::sync::OnceLock<String>,
}

impl Drop for McpService {
    fn drop(&mut self) {
        // DELETE 和空闲超时都会结束 worker。等最后一个 handler 退出后再清理。
        if let Some(token) = self.token.take() {
            let state = self.state.clone();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move { crate::mcp::end_session(&token, &state).await });
            }
        }
    }
}

fn policy_watch(
    access: &crate::access::AccessControl,
    revision: PolicyRevision,
) -> Result<tokio::sync::watch::Receiver<u64>, McpError> {
    let policy = access.subscribe();
    if *policy.borrow() != revision.0 || access.blocked_all() {
        return Err(McpError::invalid_request("访问策略已变更，请求中止", None));
    }
    Ok(policy)
}

/// 结果体 JSON → rmcp 类型的统一错误（转换失败只可能是 rmcp 模型变化，属实现 bug）。
fn from_value_error(e: serde_json::Error) -> McpError {
    McpError::internal_error(format!("结果体转换失败: {e}"), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn policy_changes_before_and_during_dispatch() {
        let access = crate::access::AccessControl::default();
        let revision = PolicyRevision(access.revision());
        let mut active = policy_watch(&access, revision).unwrap();
        access.revoke_all();
        assert!(policy_watch(&access, revision).is_err());
        assert!(active.has_changed().unwrap());
        active.wait_for(|r| *r != revision.0).await.unwrap();
        assert!(policy_watch(&access, PolicyRevision(access.revision())).is_ok());
    }
}

impl ServerHandler for McpService {
    /// initialize 的响应体：serverInfo.name 分叉自报（与 JSON 面同源），协议版本钉
    /// 2024-11-05，capabilities 与 JSON 面逐字节一致。原 `session_token` 体字段不再
    /// 携带（rmcp 类型化结构无自定义字段出口）——会话标识走 `Mcp-Session-Id` 头。
    fn get_info(&self) -> ServerConfig {
        let server_name = self
            .state
            .mcp_extensions
            .iter()
            .find_map(|e| e.server_name())
            .unwrap_or_else(|| "serial-studio".into());
        let mut tools = ToolsCapability::default();
        tools.list_changed = Some(false);
        let mut prompts = PromptsCapability::default();
        prompts.list_changed = Some(false);
        let mut capabilities = ServerCapabilities::default();
        capabilities.tools = Some(tools);
        capabilities.prompts = Some(prompts);
        let mut info = ServerConfig::new(capabilities);
        info.protocol_version = ProtocolVersion::V_2024_11_05;
        info.server_info = Implementation::new(server_name, env!("CARGO_PKG_VERSION"));
        info
    }

    /// 只报 2024-11-05：任何客户端请求协商后恒定回它（negotiate 的 fallback 落在
    /// get_info 的 preferred 版本上）——与 JSON 面的 PROTOCOL_VERSION 常量一致。
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(&[ProtocolVersion::V_2024_11_05])
    }

    /// SEP-2243 头校验（Mcp-Param-*）用的 schema 查询。只报可见面（与 tools/list
    /// 同源）；隐藏工具回 None，rmcp 跳过参数校验，调用照常分发（隐藏≠禁用）。
    fn get_tool(&self, name: &str) -> Option<Tool> {
        let list = crate::mcp::handle_tools_list(&self.state.mcp_extensions);
        list["tools"]
            .as_array()?
            .iter()
            .find(|t| t.get("name").and_then(|n| n.as_str()) == Some(name))
            .cloned()
            .and_then(|t| serde_json::from_value(t).ok())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let value = crate::mcp::handle_tools_list(&self.state.mcp_extensions);
        serde_json::from_value(value).map_err(from_value_error)
    }

    /// 工具调用走 JSON 面完整调度链（principal 解析/写闸/别名/扩展分发）。
    /// 策略竞速在这里做第二段覆盖（Q4）：会话模式下 200/SSE 头已先行返回，
    /// 中间件管不到执行段——access 策略变更即切断在途调用。
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let parts = context
            .extensions
            .get::<axum::http::request::Parts>()
            .ok_or_else(|| McpError::internal_error("缺少 HTTP 请求上下文", None))?;
        let revision = *parts
            .extensions
            .get::<PolicyRevision>()
            .ok_or_else(|| McpError::internal_error("缺少访问策略版本", None))?;
        let mut policy = policy_watch(&self.state.access, revision)?;
        let header = parts
            .headers
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| McpError::invalid_request("缺少会话标识", None))?;
        let session = self.token.get_or_init(|| header.to_owned());
        let arguments = request.arguments.map(Value::Object).unwrap_or(json!({}));
        let params = json!({ "name": request.name, "arguments": arguments });
        let grant = parts.extensions.get::<crate::access_http::Grant>().cloned();
        let local = parts
            .extensions
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .is_some_and(|peer| peer.0.ip().is_loopback())
            && !parts.headers.contains_key(axum::http::header::ORIGIN);
        if matches!(
            request.name.as_ref(),
            "credential_request" | "credential_list" | "credential_cancel" | "credential_status"
        ) && !crate::access_http::origin_allowed(
            &parts.headers,
            parts
                .extensions
                .get::<crate::access_http::SecureTransport>()
                .is_some(),
        ) {
            return Err(McpError::invalid_request("不允许跨站访问密码管理", None));
        }
        let call = crate::mcp::call_with_grant(&params, Some(session), &self.state, grant, local);
        tokio::pin!(call);
        let value = tokio::select! {
            biased;
            _ = policy.wait_for(|r| *r != revision.0) => {
                return Err(McpError::invalid_request("访问策略已变更，请求中止", None));
            }
            value = &mut call => value,
        };
        let result: CallToolResult = serde_json::from_value(value).map_err(from_value_error)?;
        Ok(CallToolResponse::from(result))
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        let value = crate::mcp::handle_prompts_list();
        serde_json::from_value(value).map_err(from_value_error)
    }

    /// 未知 prompt：JSON 面回 isError 形状（MCP 规范外的兜底），rmcp 的
    /// GetPromptResponse 表达不了该形状，这里转 -32602（文案与 JSON 面一致）。
    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, McpError> {
        let params = json!({ "name": request.name });
        let value = crate::mcp::handle_prompts_get(&params);
        let result: GetPromptResult = serde_json::from_value(value).map_err(|_| {
            McpError::invalid_params(format!("Unknown prompt: {}", request.name), None)
        })?;
        Ok(GetPromptResponse::from(result))
    }

    /// rmcp 默认文案缺 "Method not found: " 前缀——覆写保持与 JSON 面同文案。
    async fn on_custom_request(
        &self,
        request: CustomRequest,
        _context: RequestContext<RoleServer>,
    ) -> Result<CustomResult, McpError> {
        Err(McpError::new(
            ErrorCode::METHOD_NOT_FOUND,
            format!("Method not found: {}", request.method),
            None,
        ))
    }
}
