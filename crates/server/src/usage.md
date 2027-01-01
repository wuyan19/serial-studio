# 串口工具工作流指南

## 核心概念

**接收缓冲区**是 64KB FIFO，持续累积设备输出，满则丢弃最旧。

- `serial_read`：**破坏性**读取（读后清空）。
- `serial_grep`：**非破坏**搜索（可反复）。

## 凭据与审批

交互密码提示可用 credential_list() 查询全局名称（列表受限时跳过），再调用一次 credential_request(port, name?, reason?, submit?)。缺少名称或未保存时桌面提示用户输入。pending 时仅用 credential_status(request_id, wait_ms) 等待，必要时 credential_cancel(request_id)。applied 表示已输入，需重新检查程序状态。禁止自动重试或自行解除隔离。
登录已登记的 SSH 端点用 `port_open`。不要在聊天、脚本、工具参数或终端中索取或发送密码。查询提权操作用 `auth_actions(port)`，发起一次 `auth_run(port, action, args)` 后只用 `auth_status(request_id)` 查询。提示用户在本机主窗口审批或配置凭据。遇到 `outcome_unknown` 先确认实际状态，禁止自动重试。

## port 参数

`credential_request`、`auth_actions`、`auth_run`、`port_open`、`port_close` 需要指定端点。`credential_status`、`credential_cancel`、`auth_status` 接受请求号。`credential_list` 只接受可选关键词 query。除脚本库管理工具（`serial_save_script` / `serial_get_script`）外，其余工具接受可选 `port` 参数。`serial_list` 传 port 时输出该端口的详细配置；其余工具不传时，若只打开了一个串口则自动选用；打开多个时必须显式指定。

## 寻址形式

- 裸端口名：本机串口（如 `COM5`、`/dev/ttyUSB0`）。
- 完整键：远端设备端口 `设备id::COM5`,多级级联逐段透传。
- 端口别名:UI 里设置的别名(如 `GPS`),本机优先,跨设备同名歧义时报候选。
- 设备昵称作用域:设备注册时设置的昵称(如 `test::COM5`)。末段叶别名在该设备
  作用域内唯一命中时本地即解析(`test::GPS` → 该设备的 GPS 别名端口);多级
  级联后缀逐段透传,由下一跳解析。昵称在设备列表唯一。

serial_list 输出为扁平单行(键 · 别名 · 设备 · 寻址 · 状态),SSH 终端带 SSH 设备标记。

## 推荐工作流

- 简单命令-响应：`serial_send(data="AT", timeout_ms=1000)`（一步拿响应；该读取破坏性清空缓冲）。
- 等待特定输出：`serial_send`（不设 timeout_ms）→ `serial_grep(pattern="OK", timeout_ms=3000)` → `serial_clear`。send 设了 timeout_ms 时响应已被其读走，勿再 grep/read 接力。
- 不要用 `serial_read` 轮询等待——每次读都会清空缓冲区，目标未到时数据会丢。

## 陷阱

- text 模式默认追加换行(按端口配置的 line_ending)，设 `auto_newline=false` 才发原始数据。
- `serial_grep` 等待期间新数据正常进缓冲区，不阻塞数据流。