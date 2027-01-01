//! Serial Studio 服务端库：axum 路由 + 共享状态。
//!
//! 抽成 lib 是为了让 Tauri app（GUI 模式）和独立 ss-server bin（headless 模式）
//! 共用同一套路由——方案 B 的核心：一份后端，两种宿主。
//!
pub use device_service::ServiceState as AppState;
pub use device_service::*;
pub mod config;
pub mod script_logs;
pub mod settings;
pub mod supervisor;
pub mod telnet;

use axum::{
    body::Body,
    extract::Request,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Router,
};
#[cfg(test)]
use device_runtime::apply_local_override;
use rust_embed::RustEmbed;
#[cfg(test)]
use std::collections::HashMap;
use std::sync::Arc;

/// 同时允许执行的脚本数（远程 DoS 防护:每脚本一个 OS 线程 + QuickJS runtime）。
const SCRIPT_MAX_CONCURRENCY: usize = 4;

/// 构造默认状态(生产组装点)。宏定义存前端本地，服务端无状态（只执行 run_macro）。
/// opener 注入 CompositeOpener:本地串口走 serial,远端设备键路由到 DeviceClientManager
/// (core 的 RealPortOpener 仅在测试直接使用)。
/// manager 注入 AddressResolver 的 KeyResolver:别名/设备昵称解析单点在 manager 边界,
/// WS/MCP/Telnet/脚本各出口自动获得别名能力。
pub fn create_state_in(storage: &config::Storage) -> AppState {
    storage.with(|| assemble_state(Some(storage.clone())))
}

pub fn create_state() -> AppState {
    match config::Storage::current() {
        Some(storage) => create_state_in(&storage),
        None => assemble_state(None),
    }
}

pub fn studio_mcp() -> mcp::Registration {
    let mut registration = mcp::Registration::new(
        "serial-studio",
        env!("CARGO_PKG_VERSION"),
        include_str!("usage.md"),
        SCRIPT_SKILL,
    );
    registration.callable = mcp::SERIAL_V1;
    registration.listed = true;
    registration
}

fn assemble_state(storage: Option<config::Storage>) -> AppState {
    let instance_id: Arc<str> = settings::instance_id().into();
    let runtime = DeviceRuntime::assemble(storage.clone(), instance_id.clone(), None);
    let root = storage.as_ref().map(config::Storage::root);
    AppState {
        runtime,
        connections: Default::default(),
        access: Arc::new(access::AccessControl::load()),
        port_groups: Arc::new(port_groups::PortGroupsStore::from_root(root, &instance_id)),
        scripts: ScriptHost::new(
            settings::load().enable_scripting,
            SCRIPT_MAX_CONCURRENCY,
            script_logs::log_file_for,
        ),
        kickers: Default::default(),
        mcp: studio_mcp(),
        mcp_extensions: Vec::new(),
    }
}

/// 脚本编写 SKILL 全文(嵌入二进制;前端「脚本指南」对话框展示 / 复制给外部 Agent 用)。
/// skills/ 在源码树,tauri 构建整体编译,include_str! 编译期读得到(同 ui/dist 的跨目录引用)。
pub const SCRIPT_SKILL: &str = include_str!("../../../skills/serial-studio-script/SKILL.md");

/// 内嵌前端（ui/dist，编译期打入）。ss-server 单文件即"网关 + 网页"：
/// 浏览器开 http://host:port/ 直接出界面，自动连本机 /ws。
#[derive(RustEmbed)]
#[folder = "../../ui/dist"]
struct WebAsset;

/// 静态资源 + SPA 回退：命中文件就返回，否则回退 index.html。
async fn serve_web(req: Request) -> Response {
    let path = req.uri().path().trim_start_matches('/');
    if !path.is_empty() {
        if let Some(file) = WebAsset::get(path) {
            return asset_response(path, file);
        }
    }
    match WebAsset::get("index.html") {
        Some(file) => asset_response("index.html", file),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn asset_response(path: &str, file: rust_embed::EmbeddedFile) -> Response {
    let ct = mime_guess::from_path(path)
        .first_or_octet_stream()
        .to_string();
    let mut res = Response::new(Body::from(file.data.into_owned()));
    res.headers_mut()
        .insert(header::CONTENT_TYPE, ct.parse().unwrap());
    res
}

/// 构造 axum 路由。GUI/headless 共用。
pub fn create_router(state: AppState) -> Router {
    base_router(state).fallback(serve_web)
}

pub(crate) fn create_secure_router(state: AppState) -> Router {
    mark_secure(create_router(state))
}

#[cfg(test)]
mod tests {
    //! PortView 线形状契约：serde(flatten) 必须产出扁平 JSON，
    //! 前端 PortInfo 接口（{name,opened,holders,alias?}）才能无感匹配。

    use super::*;

    #[test]
    fn alias_validation_rejects_separator_and_real_port_names() {
        // 含复合键分隔符 → 污染首段切分
        assert!(validate_alias(&Some("te::st".into())).is_err());
        // None(清除)与普通名合法;真实串口名的冲突检测依赖系统枚举,
        // CI/容器上枚举常为空——此处只断言不含分隔符的普通值不被 :: 规则误杀。
        // (真实端口名冲突分支由 validate_alias 内 list_port_names 比对,环境相关,不做硬断言)
        assert!(validate_alias(&None).is_ok());
        assert!(
            validate_alias(&Some("GPS".into())).is_ok() || {
                // 若本机恰好存在名为 GPS 的串口则合法被拒——两种结果都视为规则生效
                ss_core::serial::list_port_names()
                    .iter()
                    .any(|p| p == "GPS")
            }
        );
    }

    #[test]
    fn port_view_flattens_to_flat_wire() {
        let v = PortView {
            locked: None,
            access_tls_port: None,
            info: ss_core::PortInfo {
                hardware: None,
                name: "COM7".into(),
                opened: true,
                holders: 2,
                disconnected: false,
            },
            alias: Some("GPS".into()),
            kind: None,
            instance: None,
            device: None,
        };
        let json = serde_json::to_value(&v).unwrap();
        let obj = json.as_object().unwrap();
        assert_eq!(
            obj.len(),
            5,
            "flatten 应内联 PortInfo 字段(含 disconnected) + alias;None 新字段不上线"
        );
        assert_eq!(obj["name"], "COM7");
        assert_eq!(obj["opened"], true);
        assert_eq!(obj["holders"], 2);
        assert_eq!(obj["disconnected"], false);
        assert_eq!(obj["alias"], "GPS");
    }

    /// 新字段线形状契约:kind/instance/device 为 Some 时扁平内联(device 为嵌套对象),
    /// 前端 {name,opened,holders,alias?,kind?,instance?,device?} 直读,不再解析 name。
    #[test]
    fn port_view_carries_structured_meta() {
        let v = PortView {
            locked: None,
            access_tls_port: None,
            info: ss_core::PortInfo {
                hardware: None,
                name: "ssh-uuid::shell@2".into(),
                opened: true,
                holders: 1,
                disconnected: false,
            },
            alias: None,
            kind: Some("ssh".into()),
            instance: Some(2),
            device: Some(DeviceView {
                id: "ssh-uuid".into(),
                label: "测试机".into(),
                detail: Some("wuyan@10.0.0.5:22".into()),
                via: "ssh".into(),
                online: None,
            }),
        };
        let json = serde_json::to_value(&v).unwrap();
        let obj = json.as_object().unwrap();
        assert_eq!(
            obj.len(),
            7,
            "name/opened/holders/disconnected + kind/instance/device(alias None 不上线)"
        );
        assert_eq!(obj["kind"], "ssh");
        assert_eq!(obj["instance"], 2);
        assert_eq!(obj["device"]["id"], "ssh-uuid");
        assert_eq!(obj["device"]["label"], "测试机");
        assert_eq!(obj["device"]["detail"], "wuyan@10.0.0.5:22");
        assert_eq!(obj["device"]["via"], "ssh");
        assert!(!obj["device"].as_object().unwrap().contains_key("online"));
        // 旧版对端视角:未知新字段整体缺省 → None(平滑降级)
        let legacy: PortView = serde_json::from_value(serde_json::json!({
            "name": "COM3", "opened": false, "holders": 0
        }))
        .unwrap();
        assert_eq!(legacy.info.hardware, None);
        let usb: PortView = serde_json::from_value(serde_json::json!({
            "name": "COM3", "opened": false, "holders": 0, "hardware": "CH340"
        }))
        .unwrap();
        assert_eq!(usb.info.hardware.as_deref(), Some("CH340"));
        assert_eq!(serde_json::to_value(usb).unwrap()["hardware"], "CH340");
        assert_eq!(legacy.kind, None);
        assert_eq!(legacy.instance, None);
        assert_eq!(legacy.device, None);
    }

    /// 远端桶 device 改写规则:缺失(旧版对端)/via=local(对端自称本机)→ 直连设备
    /// 视角;对端的 SSH/远端设备原样保留(绝对属主不变量)。
    #[test]
    fn rewrite_remote_device_translates_peer_local_only() {
        let direct = DeviceView {
            id: "dev-b".into(),
            label: "中转机".into(),
            detail: Some("10.0.0.2:18700".into()),
            via: "remote".into(),
            online: Some(true),
        };
        // 旧版对端:字段缺失 → 改写为直连设备
        let mut none = None;
        rewrite_remote_device(&mut none, &direct);
        assert_eq!(none.as_ref().unwrap().id, "dev-b");
        // 新版对端的本机串口(via=local)→ 改写
        let mut peer_local = Some(DeviceView {
            id: "local".into(),
            label: "本地".into(),
            detail: None,
            via: "local".into(),
            online: None,
        });
        rewrite_remote_device(&mut peer_local, &direct);
        assert_eq!(peer_local.as_ref().unwrap().id, "dev-b");
        // 对端自己的 SSH 设备 → 原样(绝对属主)
        let mut peer_ssh = Some(DeviceView {
            id: "ssh-c".into(),
            label: "origin".into(),
            detail: Some("root@10.0.0.3:22".into()),
            via: "ssh".into(),
            online: None,
        });
        rewrite_remote_device(&mut peer_ssh, &direct);
        assert_eq!(peer_ssh.as_ref().unwrap().id, "ssh-c");
        // 对端的远端设备(级联 origin)→ 原样
        let mut peer_remote = Some(DeviceView {
            id: "dev-c".into(),
            label: "origin-ss".into(),
            detail: Some("10.0.0.3:18700".into()),
            via: "remote".into(),
            online: Some(true),
        });
        rewrite_remote_device(&mut peer_remote, &direct);
        assert_eq!(peer_remote.as_ref().unwrap().id, "dev-c");
    }

    #[test]
    fn endpoint_kind_and_instance_no() {
        assert_eq!(endpoint_kind("shell"), "ssh");
        assert_eq!(endpoint_kind("exec"), "exec"); // 未知值透传(字符串枚举)
        assert_eq!(instance_no("shell@2"), Some(2));
        assert_eq!(instance_no("shell"), None);
        assert_eq!(instance_no("a@b"), None); // 尾段非数字 → 端点名,非实例
    }

    /// 旧版对端多级行的 origin 合成:多段线名 → 首段为属主(via=remote);
    /// 裸名 → None(对端自家串口,走直连改写)。与改写函数组合后不归中转。
    #[test]
    fn legacy_origin_view_synthesizes_first_segment() {
        let origin = legacy_origin_view("dev-c::COM3").unwrap();
        assert_eq!(origin.id, "dev-c");
        assert_eq!(origin.via, "remote");
        assert_eq!(origin.label, "dev-c"); // 无昵称来源,id 即展示名
        assert_eq!(origin.detail, None);
        assert_eq!(legacy_origin_view("COM3"), None, "裸名=对端自家串口");
        // 组合:合成的 origin 视角经直连改写不被覆盖(via=remote 非 local)
        let direct = DeviceView {
            id: "dev-b".into(),
            label: "中转".into(),
            detail: None,
            via: "remote".into(),
            online: Some(true),
        };
        let mut device = legacy_origin_view("dev-c::COM3");
        rewrite_remote_device(&mut device, &direct);
        assert_eq!(device.as_ref().unwrap().id, "dev-c", "多级行不归直连中转");
        // 裸名(无 legacy 视图)仍归直连设备
        let mut bare = legacy_origin_view("COM3");
        rewrite_remote_device(&mut bare, &direct);
        assert_eq!(bare.as_ref().unwrap().id, "dev-b");
    }

    /// 回归(PC3 远程显示 1 而非 3):远端设备端口的 holders 必须保留远端桶缓存值
    /// (hub 权威计数),本地快照只覆盖 opened/disconnected——本地 holders 只计本机
    /// 附着会话,一旦覆盖,PC3 自己开 PC1 的口会把 3 盖成 1。
    #[test]
    fn local_override_keeps_remote_holders() {
        let mut views = vec![PortView {
            locked: None,
            access_tls_port: None,
            // 远端桶条目:hub 上报 opened/holders=3(PC1 窗口 + PC2 web + PC3 设备连接)
            info: ss_core::PortInfo {
                hardware: None,
                name: "uuid-pc1::COM3".into(),
                opened: true,
                holders: 3,
                disconnected: false,
            },
            alias: None,
            kind: None,
            instance: None,
            device: None,
        }];
        // 本地快照(PC3 自己的 manager map):同复合键,opened/holders 只反映本机 1 个窗口会话
        let snap: HashMap<String, ss_core::PortInfo> = HashMap::from([(
            "uuid-pc1::COM3".into(),
            ss_core::PortInfo {
                hardware: None,
                name: "uuid-pc1::COM3".into(),
                opened: true,
                holders: 1,
                disconnected: false,
            },
        )]);
        apply_local_override(&mut views, &snap);
        let v = &views[0];
        assert_eq!(v.info.holders, 3, "holders 不得被本地值覆盖");
        assert!(v.info.opened, "opened 仍以本地快照为准");

        // 断连兜底仍生效:本地 drainer 红标覆盖远端缓存里的 disconnected=false
        let mut views2 = vec![PortView {
            locked: None,
            access_tls_port: None,
            info: ss_core::PortInfo {
                hardware: None,
                name: "uuid-pc1::COM3".into(),
                opened: true,
                holders: 3,
                disconnected: false,
            },
            alias: None,
            kind: None,
            instance: None,
            device: None,
        }];
        let snap2: HashMap<String, ss_core::PortInfo> = HashMap::from([(
            "uuid-pc1::COM3".into(),
            ss_core::PortInfo {
                hardware: None,
                name: "uuid-pc1::COM3".into(),
                opened: false,
                holders: 1,
                disconnected: true,
            },
        )]);
        apply_local_override(&mut views2, &snap2);
        assert!(views2[0].info.disconnected, "disconnected 以本地为唯一真相");
        assert!(!views2[0].info.opened);
        assert_eq!(
            views2[0].info.holders, 3,
            "断连后 holders 保留最后一次远端值"
        );
    }

    #[test]
    fn port_view_skips_none_alias() {
        let v = PortView {
            locked: None,
            access_tls_port: None,
            info: ss_core::PortInfo {
                hardware: None,
                name: "COM3".into(),
                opened: false,
                holders: 0,
                disconnected: false,
            },
            alias: None,
            kind: None,
            instance: None,
            device: None,
        };
        let json = serde_json::to_value(&v).unwrap();
        let obj = json.as_object().unwrap();
        assert!(!obj.contains_key("alias"), "None alias 不应出现在线上");
        assert_eq!(obj.len(), 4);
    }

    #[test]
    fn passthrough_allows_bare_and_multilevel() {
        // 一级(现状形态):远端自己的口,照常透传
        assert_eq!(
            passthrough_port_key("dev-b", "COM7", "inst-a"),
            Some("dev-b::COM7".into())
        );
        // 二级(远端的远端桶,即本次放宽):A→B→C 的 C 口
        assert_eq!(
            passthrough_port_key("dev-b", "dev-c::COM7", "inst-a"),
            Some("dev-b::dev-c::COM7".into())
        );
        // 三跳(上限内)
        assert_eq!(
            passthrough_port_key("a", "b::c::COM7", "self"),
            Some("a::b::c::COM7".into())
        );
    }

    #[test]
    fn passthrough_drops_repeated_segment_loops() {
        // 自连第二轮:镜像条目回到自己远端桶,compose 后本机段重复
        assert_eq!(passthrough_port_key("dev-me", "dev-me::COM7", "self"), None);
        // 互注册绕回:ab::ba::ab(第三轮增殖被斩断)
        assert_eq!(passthrough_port_key("ab", "ba::ab::COM7", "self"), None);
        // 非环的重复段形态不涉及本机也照斩——结构性判据只看段链
        assert_eq!(passthrough_port_key("ab", "cd::ab::COM7", "self"), None);
    }

    #[test]
    fn passthrough_semantic_ghost_detection() {
        // 语义判据(段名=实例 id 生效):非首段含本机实例 id = 绕回幽灵。
        // 互注册:B 上报"我下级有 A 的口",线名首段是 A 的实例 id
        let ghost = passthrough_port_key("inst-b", "inst-a::COM7", "inst-a");
        assert_eq!(ghost, None, "非首段含本机 id 应识别为幽灵丢弃");
        // 多级绕回:链中任何非首段位置含本机 id 都斩
        assert_eq!(passthrough_port_key("b", "c::inst-a::COM7", "inst-a"), None);
        // 首段豁免:自连镜像,首段=本机段(本机 compose 产生),合法保留
        assert_eq!(
            passthrough_port_key("inst-a", "COM7", "inst-a"),
            Some("inst-a::COM7".into()),
            "自连一级镜像合法(首段豁免)"
        );
        // 非本机 id 不受语义判据影响(仅结构判据管)
        assert_eq!(
            passthrough_port_key("inst-b", "inst-c::COM7", "inst-a"),
            Some("inst-b::inst-c::COM7".into())
        );
    }

    #[test]
    fn passthrough_drops_excessive_depth() {
        // 5 段(四跳)超上限:病态长链兜底
        assert_eq!(passthrough_port_key("a", "b::c::d::COM7", "self"), None);
        // 4 段(三跳)恰好在上限内
        assert!(passthrough_port_key("a", "b::c::COM7", "self").is_some());
    }
}
