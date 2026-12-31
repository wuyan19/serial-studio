//! 本地串口打开与列举。Windows 使用原生 Overlapped I/O，
//! 其他平台使用 serialport，同样通过 [`crate::port_io::PortIo`] 交付。

use crate::error::SerialError;
use crate::port_io::PortIo;
#[cfg(not(windows))]
use crate::port_io::SerialPortIo;
use crate::types::{DataBits, FlowControl, Parity, SerialConfig, StopBits};

#[cfg(windows)]
mod overlapped;

#[cfg(windows)]
pub fn open(name: &str, config: &SerialConfig) -> Result<Box<dyn PortIo>, SerialError> {
    overlapped::open(name, config).map_err(|e| convert_open_error(name, e.into()))
}

/// 打开串口（同步阻塞，调用方应在 spawn_blocking 中调用）。
#[cfg(not(windows))]
pub fn open(name: &str, config: &SerialConfig) -> Result<Box<dyn PortIo>, SerialError> {
    serialport::new(name, config.baud_rate)
        .data_bits(to_data_bits(config.data_bits))
        .stop_bits(to_stop_bits(config.stop_bits))
        .parity(to_parity(config.parity))
        .flow_control(to_flow_control(config.flow_control))
        .timeout(std::time::Duration::from_millis(config.timeout_ms))
        .open()
        .map(|p| Box::new(SerialPortIo::new(p)) as Box<dyn PortIo>)
        .map_err(|e| convert_open_error(name, e))
}

/// 名称是唯一寻址键，hardware 只用于展示。
#[derive(Clone)]
pub(crate) struct ListedPort {
    pub name: String,
    pub hardware: Option<String>,
}

fn usb_label(name: &str, vid: u16, pid: u16, product: Option<&str>) -> String {
    // Windows 的友好名称常自带 "(COM3)"。不重复端口名，也不展示设备序列号。
    let product = product.unwrap_or_default().trim();
    let product = product
        .strip_suffix(&format!("({name})"))
        .unwrap_or(product)
        .trim();
    let upper = product.to_ascii_uppercase();
    // USB ID 可能对应多个型号，优先采用设备报告的具体型号。
    let family = match (vid, pid) {
        (0x1a86, 0x7523) => Some(("CH34", "CH340/CH341")),
        (0x10c4, 0xea60) => Some(("CP210", "CP210x")),
        (0x0403, 0x6001) => Some(("FT232", "FTDI FT232 系列")),
        (0x067b, 0x2303) => Some(("PL2303", "PL2303")),
        _ => None,
    };
    if let Some((prefix, label)) = family {
        if !upper.contains(prefix) {
            return format!("{label} USB 转串口");
        }
    }
    if product.is_empty()
        || product == name
        || matches!(
            upper.as_str(),
            "USB SERIAL PORT" | "USB SERIAL DEVICE" | "USB SERIAL" | "USB2.0-SERIAL"
        )
    {
        format!("USB 串口 {vid:04X}:{pid:04X}")
    } else {
        product.to_owned()
    }
}

// Windows 的 serialport 将系统蓝牙串口归为 Unknown。只读当前串口映射，
// 不扫描历史配对记录，映射不可用时保留原来的端口名。
#[cfg(windows)]
fn bluetooth_ports() -> windows_registry::Result<Vec<String>> {
    let key = windows_registry::LOCAL_MACHINE.open(r"HARDWARE\DEVICEMAP\SERIALCOMM")?;
    let ports = key
        .values()?
        .filter(|(path, _)| path.to_ascii_lowercase().starts_with(r"\device\bthmodem"))
        .filter_map(|(_, value)| String::try_from(value).ok())
        .collect();
    Ok(ports)
}

fn hardware_label(port: &serialport::SerialPortInfo, bluetooth: &[String]) -> Option<String> {
    use serialport::SerialPortType::*;
    match &port.port_type {
        UsbPort(usb) => Some(usb_label(
            &port.port_name,
            usb.vid,
            usb.pid,
            usb.product.as_deref(),
        )),
        BluetoothPort => Some("Bluetooth 蓝牙串口".into()),
        Unknown if bluetooth.contains(&port.port_name) => Some("Bluetooth 蓝牙串口".into()),
        _ => None,
    }
}

/// 列出系统可用串口名(500ms TTL 缓存)。
/// list 是高频路径(每 WS/IPC 客户端 × 每次列表刷新都调),Windows 枚举一次
/// ~1-20ms 且在调用线程同步执行;USB 插拔最迟 500ms 后可见,可接受。
pub fn list_port_names() -> Vec<String> {
    list_ports().into_iter().map(|p| p.name).collect()
}

/// 名称与硬件描述共享一次枚举和 500ms 缓存。
pub(crate) fn list_ports() -> Vec<ListedPort> {
    use std::sync::Mutex;
    static CACHE: Mutex<Option<(std::time::Instant, Vec<ListedPort>)>> = Mutex::new(None);
    const TTL: std::time::Duration = std::time::Duration::from_millis(500);

    let mut cache = CACHE.lock().unwrap();
    if let Some((at, names)) = cache.as_ref() {
        if at.elapsed() < TTL {
            return names.clone();
        }
    }
    #[cfg(windows)]
    let bluetooth = bluetooth_ports().unwrap_or_default();
    #[cfg(not(windows))]
    let bluetooth = Vec::new();
    let names: Vec<ListedPort> = serialport::available_ports()
        .unwrap_or_default()
        .into_iter()
        .map(|p| ListedPort {
            hardware: hardware_label(&p, &bluetooth),
            name: p.port_name,
        })
        .collect();
    *cache = Some((std::time::Instant::now(), names.clone()));
    names
}

#[cfg(not(windows))]
fn to_data_bits(d: DataBits) -> serialport::DataBits {
    match d {
        DataBits::Five => serialport::DataBits::Five,
        DataBits::Six => serialport::DataBits::Six,
        DataBits::Seven => serialport::DataBits::Seven,
        DataBits::Eight => serialport::DataBits::Eight,
    }
}

#[cfg(not(windows))]
fn to_stop_bits(s: StopBits) -> serialport::StopBits {
    match s {
        StopBits::One => serialport::StopBits::One,
        StopBits::Two => serialport::StopBits::Two,
    }
}

#[cfg(not(windows))]
fn to_parity(p: Parity) -> serialport::Parity {
    match p {
        Parity::None => serialport::Parity::None,
        Parity::Odd => serialport::Parity::Odd,
        Parity::Even => serialport::Parity::Even,
    }
}

#[cfg(not(windows))]
fn to_flow_control(f: FlowControl) -> serialport::FlowControl {
    match f {
        FlowControl::None => serialport::FlowControl::None,
        FlowControl::Software => serialport::FlowControl::Software,
        FlowControl::Hardware => serialport::FlowControl::Hardware,
    }
}

fn convert_open_error(port: &str, e: serialport::Error) -> SerialError {
    use serialport::ErrorKind;
    let msg = e.to_string();

    // Windows：serialport 把 ERROR_ACCESS_DENIED（占用）也归为 NoDevice，
    // sharing violation 则落 Io(Other)。NoDevice 不能直接当"不存在"——
    // 端口在册（系统能枚举到）却打不开，才是占用。用枚举结果 + 文案来区分。
    let listed = serialport::available_ports()
        .ok()
        .map(|ps| ps.iter().any(|p| p.port_name == port));

    // PermissionDenied 不进这个启发式——两端语义不同，见 permission_error。
    let looks_busy = matches!(
        e.kind(),
        ErrorKind::NoDevice | ErrorKind::Io(std::io::ErrorKind::NotFound)
    ) || is_busy_hint(&msg);

    if listed == Some(true) && looks_busy {
        return SerialError::Busy(port.to_string());
    }

    match e.kind() {
        ErrorKind::NoDevice | ErrorKind::Io(std::io::ErrorKind::NotFound) => {
            SerialError::NotFound(port.to_string())
        }
        ErrorKind::Io(std::io::ErrorKind::PermissionDenied) => permission_error(port),
        _ => SerialError::OpenFailed {
            port: port.to_string(),
            message: msg,
            detail: None,
        },
    }
}

/// 错误消息是否暗示"被占用"（兼容 Windows 中/英文系统文案）。
fn is_busy_hint(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("拒绝访问")
        || m.contains("另一个进程")
        || m.contains("被占用")
        || m.contains("access is denied")
        || m.contains("being used by another process")
        || m.contains("sharing violation")
}

/// PermissionDenied 的平台语义：Windows 上 `ERROR_ACCESS_DENIED` 意味着端口
/// 被别的进程独占，按占用处理；Unix 上 `EACCES` 是字面意义的无权访问
/// （用户不在 dialout 组 / udev 权限），此时系统里往往根本没有占用者，
/// 报 Busy 会把排查方向带偏。
#[cfg(windows)]
fn permission_error(port: &str) -> SerialError {
    SerialError::Busy(port.to_string())
}

#[cfg(not(windows))]
fn permission_error(port: &str) -> SerialError {
    SerialError::PermissionDenied(port.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_description_prefers_specific_models_and_cleans_windows_names() {
        for (vid, pid, product, expected) in [
            (
                0x1a86,
                0x7523,
                "USB-SERIAL CH340 (COM3)",
                "USB-SERIAL CH340",
            ),
            (0x1a86, 0x7523, "USB2.0-Serial", "CH340/CH341 USB 转串口"),
            (0x10c4, 0xea60, "CP2102N USB UART", "CP2102N USB UART"),
            (0x10c4, 0xea60, "", "CP210x USB 转串口"),
            (
                0x0403,
                0x6001,
                "USB Serial Port (COM3)",
                "FTDI FT232 系列 USB 转串口",
            ),
            (0x067b, 0x2303, "", "PL2303 USB 转串口"),
            (0xabcd, 1, "  Lab Console  ", "Lab Console"),
            (0xabcd, 1, "USB Serial Device", "USB 串口 ABCD:0001"),
        ] {
            assert_eq!(usb_label("COM3", vid, pid, Some(product)), expected);
        }
        assert_eq!(usb_label("COM3", 0xabcd, 1, None), "USB 串口 ABCD:0001");
    }

    #[test]
    fn bluetooth_and_unknown_ports() {
        use serialport::{SerialPortInfo, SerialPortType};
        let mut port = SerialPortInfo {
            port_name: "COM7".into(),
            port_type: SerialPortType::Unknown,
        };
        assert_eq!(hardware_label(&port, &[]), None);
        let expected = Some("Bluetooth 蓝牙串口".to_owned());
        assert_eq!(hardware_label(&port, &["COM7".into()]), expected);
        port.port_type = SerialPortType::BluetoothPort;
        assert_eq!(hardware_label(&port, &[]), expected);
    }

    #[test]
    fn permission_denied_maps_per_platform() {
        let e = serialport::Error::new(
            serialport::ErrorKind::Io(std::io::ErrorKind::PermissionDenied),
            "permission denied",
        );
        let err = convert_open_error("/dev/ttyUSB0", e);
        #[cfg(unix)]
        assert!(
            matches!(&err, SerialError::PermissionDenied(p) if p == "/dev/ttyUSB0"),
            "{err:?}"
        );
        #[cfg(windows)]
        assert!(
            matches!(&err, SerialError::Busy(p) if p == "/dev/ttyUSB0"),
            "{err:?}"
        );
    }
}
