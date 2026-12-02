//! CoreDevice HID 遥控：触摸、按键、方向与铰链。
//!
//! 同步 go-ios `ios/hid` 在 2026-11 之后的扩展：
//! - `63c0d57` 边缘手势：digitizer 事件带 `edge`，只有从屏幕边缘起手的滑动才能触发
//!   系统手势（回主屏、控制中心/通知中心、返回）；
//! - `794aab7` 硬件按键与静音开关：按键按 HID usage page/code 与默认按住时长发送；
//! - `99f98ba`/`e84d35a` 方向与铰链：非折叠机走 `devicecontrol`，折叠机走
//!   virtualization 的 `orientation-picker-control`/`hinge-slider-control`；
//! - `ce32dae` 铰链角度回读：`deviceinfo` 的 `monitormotion` 侧信道流式上报，
//!   并用「在用屏幕」校验读数（手工折叠后传感器会继续抖动）。
//!
//! 认证门槛：设备只在 displayservice 媒体流活跃期间把合成 HID 事件路由为真实
//! 输入，否则静默丢弃——发送成功不等于已生效（与 go-ios 一致）。

use std::time::Duration;

use idevice::RsdService;
use idevice::services::core_device::{
    ButtonState, DigitizerEdge, IndigoHidClient, UniversalHidServiceClient,
};
use idevice::xpc::{Dictionary, RemoteXpcClient, XPCObject};

use crate::backend::{RsdServiceKind, UserSpaceTunnel};
use crate::error::{CoreError, CoreResult};
use crate::real::{IdeviceSharedRsdSocket, map_device_error};

/// `devicecontrol` 的方向请求特性标识（go-ios `orientationFeatureIdentifier`）。
const ORIENTATION_FEATURE_IDENTIFIER: &str =
    "com.apple.coredevice.feature.remote.devicecontrol.orientation";
/// `deviceinfo` 的运动会话特性标识与铰链侧信道 action。
const MONITOR_MOTION_FEATURE_IDENTIFIER: &str = "com.apple.coredevice.feature.monitormotion";
const HINGE_ANGLE_ACTION: &str = "com.apple.coredevice.action.streamhingeangle";

/// virtualization 控件：折叠机的铰链滑杆与方向选择器。
const VIRTUALIZATION_USAGE_PAGE: u64 = 0xff61;
const VIRTUALIZATION_USAGE: u64 = 0x5b;
/// universal HID 服务里 virtualization 控件所在的 service id（go-ios `0x500`）。
const VIRTUALIZATION_SERVICE_ID: u64 = 0x500;

const HINGE_CONTROL: &str = "hinge-slider-control";
const ORIENTATION_CONTROL: &str = "orientation-picker-control";

/// 铰链角度（度），与设备 hub 的折叠按钮一致。
pub(crate) const HINGE_CLOSED: f64 = 0.0;
pub(crate) const HINGE_HALF_OPEN: f64 = 130.0;
pub(crate) const HINGE_OPEN_FLAT: f64 = 180.0;

/// 折叠机两块内建屏的分界角度（iPhone Duo + iOS 27 实测）：外屏 ≤ 90°，
/// 内屏 ≥ 130°，之间取决于铰链最后往哪边动。
const COVER_DISPLAY_MAX_ANGLE: f64 = 90.0;
const INNER_DISPLAY_MIN_ANGLE: f64 = 130.0;

/// 铰链回读的超时（go-ios `hingeAngleTimeout`）。
const HINGE_ANGLE_TIMEOUT: Duration = Duration::from_secs(5);
/// HID/侧信道连接关闭前的宽限期：关闭得立刻，最后一条事件会丢（iPhone Duo 实测
/// 50 ms 够用，这里取 go-ios 的 250 ms）。
const CLOSE_GRACE: Duration = Duration::from_millis(250);
/// deviceinfo 每步的超时。
const DEVICEINFO_TIMEOUT: Duration = Duration::from_secs(10);

/// CoreDevice Indigo HID 客户端（`com.apple.coredevice.hid.indigo`）。
pub(crate) type IndigoClient = IndigoHidClient<Box<dyn idevice::ReadWrite>>;

/// 硬件按键，按设备 hub 的方式按压。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Button {
    /// 主屏键。约 150 ms 内连按两次打开多任务。
    Home,
    VolumeUp,
    VolumeDown,
    Lock,
    /// 相机控制键。按一次还是 150 ms 内按两次打开相机由设备设置决定。
    CameraControl,
    /// 操作按钮，需按住约一秒才生效。
    Action,
}

impl Button {
    pub(crate) const ALL: [Self; 6] = [
        Self::Home,
        Self::VolumeUp,
        Self::VolumeDown,
        Self::Lock,
        Self::CameraControl,
        Self::Action,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::VolumeUp => "volumeup",
            Self::VolumeDown => "volumedown",
            Self::Lock => "lock",
            Self::CameraControl => "cameracontrol",
            Self::Action => "action",
        }
    }

    /// HID usage page、usage code 与单击的默认按住时长。
    pub(crate) fn usage(self) -> (u64, u64, Duration) {
        match self {
            Self::Home => (0x0c, 0x40, Duration::from_millis(1)),
            Self::VolumeUp => (0x0c, 0xe9, Duration::from_millis(250)),
            Self::VolumeDown => (0x0c, 0xea, Duration::from_millis(250)),
            Self::Lock => (0x0c, 0x30, Duration::from_millis(250)),
            Self::CameraControl => (0xff00, 0x66, Duration::from_millis(250)),
            Self::Action => (0x0b, 0x2d, Duration::from_secs(1)),
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|button| button.name().eq_ignore_ascii_case(value))
    }

    pub(crate) fn names() -> String {
        Self::ALL
            .iter()
            .map(|button| button.name())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// 静音开关（有拨片的 iPhone）：设备 hub 为每个位置发一条事件，而不是按下/抬起。
/// 位置属于连接本身——连接关闭后设备重新以物理拨片为准。位置的 wire 值是 1（ring）
/// /2（silent），与按键的 Down/Up 同值。
const MUTE_SWITCH_USAGE_PAGE: u64 = 0x0b;
const MUTE_SWITCH_USAGE_CODE: u64 = 0x2e;

/// 设备持握方向，按 `UIDeviceOrientation` 命名。只有前台 app 支持该方向时显示
/// 才会跟着转；主屏固定竖屏。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Orientation {
    Portrait,
    /// 设备横放，前置摄像头在左侧。
    LandscapeLeft,
    PortraitUpsideDown,
    /// 设备横放，前置摄像头在右侧。
    LandscapeRight,
}

impl Orientation {
    pub(crate) const ALL: [Self; 4] = [
        Self::Portrait,
        Self::LandscapeLeft,
        Self::PortraitUpsideDown,
        Self::LandscapeRight,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Portrait => "portrait",
            Self::LandscapeLeft => "landscapeleft",
            Self::PortraitUpsideDown => "portraitupsidedown",
            Self::LandscapeRight => "landscaperight",
        }
    }

    /// `devicecontrol` 的方向名。
    fn device_control_name(self) -> &'static str {
        match self {
            Self::Portrait => "portrait",
            Self::LandscapeLeft => "landscapeLeft",
            Self::PortraitUpsideDown => "portraitUpsideDown",
            Self::LandscapeRight => "landscapeRight",
        }
    }

    /// 折叠机方向选择器的取值。
    fn picker_name(self) -> &'static str {
        match self {
            Self::Portrait => "portrait",
            Self::LandscapeLeft => "landscape-left",
            Self::PortraitUpsideDown => "pud",
            Self::LandscapeRight => "landscape-right",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|orientation| orientation.name().eq_ignore_ascii_case(value))
    }

    fn from_device_control_name(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|orientation| orientation.device_control_name() == value)
    }

    pub(crate) fn names() -> String {
        Self::ALL
            .iter()
            .map(|orientation| orientation.name())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// 解析 `--edge` 取值。只有从屏幕边缘起手的滑动才会被 iOS 识别为系统手势。
pub(crate) fn parse_edge(value: &str) -> Option<DigitizerEdge> {
    match value.to_ascii_lowercase().as_str() {
        "none" => Some(DigitizerEdge::None),
        "top" => Some(DigitizerEdge::Top),
        "left" => Some(DigitizerEdge::Left),
        "bottom" => Some(DigitizerEdge::Bottom),
        "right" => Some(DigitizerEdge::Right),
        _ => None,
    }
}

/// `--edge` 的规范化名称，用于结果回显。
pub(crate) fn edge_name(edge: DigitizerEdge) -> &'static str {
    match edge {
        DigitizerEdge::None => "none",
        DigitizerEdge::Top => "top",
        DigitizerEdge::Left => "left",
        DigitizerEdge::Bottom => "bottom",
        DigitizerEdge::Right => "right",
    }
}

/// 铰链预设角度：`close`/`halfopen`/`open`。
pub(crate) fn hinge_preset(value: &str) -> Option<f64> {
    match value.to_ascii_lowercase().as_str() {
        "close" | "closed" => Some(HINGE_CLOSED),
        "halfopen" | "half-open" => Some(HINGE_HALF_OPEN),
        "open" | "openflat" | "open-flat" => Some(HINGE_OPEN_FLAT),
        _ => None,
    }
}

/// 把铰链读数限制在 0–180°：合上的 iPhone Duo 会读到略低于 0。
pub(crate) fn clamp_hinge_angle(degrees: f64) -> f64 {
    degrees.clamp(HINGE_CLOSED, HINGE_OPEN_FLAT)
}

/// 设备上「在用的那块屏」是否折叠机的内屏（较大的一块）。在用屏是背光打开的那块，
/// `active` 只在同分时用来打破平局——设备可能让一块暗屏保持 active。
pub(crate) fn inner_display_in_use(info: &plist::Value) -> bool {
    let Some(displays) = displays(info) else {
        return false;
    };
    let mut in_use_area = 0.0_f64;
    let mut largest_area = 0.0_f64;
    let mut best_rank = 0;
    for display in displays {
        let Some(display) = display.as_dictionary() else {
            continue;
        };
        if is_external(display) {
            continue;
        }
        let area = display_area(display);
        largest_area = largest_area.max(area);
        let mut rank = 0;
        if display
            .get("backlightState")
            .and_then(plist::Value::as_string)
            == Some("activeOn")
        {
            rank += 2;
        }
        if display.get("active").and_then(plist::Value::as_boolean) == Some(true) {
            rank += 1;
        }
        if rank > best_rank {
            in_use_area = area;
            best_rank = rank;
        }
    }
    in_use_area > 0.0 && (in_use_area - largest_area).abs() < f64::EPSILON
}

/// 设备按哪块屏算「在用」时该用的铰链角度：读数与在用屏相符就用读数，否则取那块屏
/// 对应区间的端点（内屏 180°、外屏 0°）。返回 `(角度, 是否采用读数)`。
///
/// 手工折叠后铰链传感器会在稳定前继续发小样本，那些样本会压过同时下发的铰链设置：
/// 手工合上后再设 180°，iPhone Duo 仍读到约 0°，而内屏已在用。
pub(crate) fn hinge_angle_in_use(read: f64, info: &plist::Value) -> (f64, bool) {
    let read = clamp_hinge_angle(read);
    let inner = inner_display_in_use(info);
    if (inner && read > COVER_DISPLAY_MAX_ANGLE) || (!inner && read < INNER_DISPLAY_MIN_ANGLE) {
        return (read, true);
    }
    if inner {
        (HINGE_OPEN_FLAT, false)
    } else {
        (HINGE_CLOSED, false)
    }
}

/// 内建屏数量：折叠机的内屏和外屏都列出来，折叠与否都算。
pub(crate) fn count_built_in_displays(info: &plist::Value) -> usize {
    displays(info)
        .map(|displays| {
            displays
                .iter()
                .filter(|display| {
                    display
                        .as_dictionary()
                        .is_some_and(|display| !is_external(display))
                })
                .count()
        })
        .unwrap_or(0)
}

fn displays(info: &plist::Value) -> Option<&Vec<plist::Value>> {
    info.as_dictionary()?.get("displays")?.as_array()
}

fn is_external(display: &plist::Dictionary) -> bool {
    display
        .get("external")
        .and_then(plist::Value::as_boolean)
        .unwrap_or(false)
}

/// 屏幕像素面积，取自 `bounds: [[x, y], [w, h]]`。
fn display_area(display: &plist::Dictionary) -> f64 {
    let Some(bounds) = display.get("bounds").and_then(plist::Value::as_array) else {
        return 0.0;
    };
    if bounds.len() != 2 {
        return 0.0;
    }
    let Some(size) = bounds[1].as_array() else {
        return 0.0;
    };
    if size.len() != 2 {
        return 0.0;
    }
    plist_number(&size[0]) * plist_number(&size[1])
}

fn plist_number(value: &plist::Value) -> f64 {
    match value {
        plist::Value::Integer(value) => value
            .as_signed()
            .map(|value| value as f64)
            .or_else(|| value.as_unsigned().map(|value| value as f64))
            .unwrap_or(0.0),
        plist::Value::Real(value) => *value,
        _ => 0.0,
    }
}

/// virtualization 控件的取值：铰链是 range（角度），方向选择器是 enum（字符串）。
#[derive(Debug, Clone, Copy)]
pub(crate) enum ControlValue<'a> {
    Range(f64),
    Enum(&'a str),
}

/// virtualization 数据是一份小型序列化字典：8 字节头，随后每个键和值各有 4 字节头
/// （低 3 字节长度、最高字节类型），内容补齐到 4 字节；最后一个值的类型带 0x80。
const VIRTUALIZATION_HEADER: [u8; 8] = [0xd3, 0, 0, 0, 4, 0, 0, 0x81];
const VIRTUALIZATION_KEY: u8 = 0x08;
const VIRTUALIZATION_STRING: u8 = 0x09;
const VIRTUALIZATION_DOUBLE: u8 = 0x04;
const VIRTUALIZATION_LAST: u8 = 0x80;
/// double 的 4 字节头不带长度。
const VIRTUALIZATION_DOUBLE_HEADER: u8 = 0x3f;
const VIRTUALIZATION_PROVIDER: &str = "com.apple.Virtualization.VirtualMachines";

pub(crate) fn encode_virtualization_control(control: &str, value: ControlValue<'_>) -> Vec<u8> {
    let mut bytes = VIRTUALIZATION_HEADER.to_vec();
    append_virtualization_string(&mut bytes, VIRTUALIZATION_KEY, "provider");
    append_virtualization_string(&mut bytes, VIRTUALIZATION_STRING, VIRTUALIZATION_PROVIDER);
    append_virtualization_string(&mut bytes, VIRTUALIZATION_KEY, "source");
    append_virtualization_string(&mut bytes, VIRTUALIZATION_STRING, control);
    append_virtualization_string(&mut bytes, VIRTUALIZATION_KEY, "type");
    let kind = match value {
        ControlValue::Range(_) => "range",
        ControlValue::Enum(_) => "enum",
    };
    append_virtualization_string(&mut bytes, VIRTUALIZATION_STRING, kind);
    append_virtualization_string(&mut bytes, VIRTUALIZATION_KEY, "value");
    match value {
        ControlValue::Enum(text) => append_virtualization_string(
            &mut bytes,
            VIRTUALIZATION_STRING | VIRTUALIZATION_LAST,
            text,
        ),
        ControlValue::Range(degrees) => {
            bytes.extend_from_slice(&[
                VIRTUALIZATION_DOUBLE_HEADER,
                0,
                0,
                VIRTUALIZATION_DOUBLE | VIRTUALIZATION_LAST,
            ]);
            bytes.extend_from_slice(&degrees.to_le_bytes());
        }
    }
    bytes
}

fn append_virtualization_string(bytes: &mut Vec<u8>, kind: u8, text: &str) {
    let mut body = text.as_bytes().to_vec();
    if kind & !VIRTUALIZATION_LAST == VIRTUALIZATION_KEY {
        body.push(0);
    }
    let length = body.len();
    bytes.push(length as u8);
    bytes.push((length >> 8) as u8);
    bytes.push((length >> 16) as u8);
    bytes.push(kind);
    bytes.extend_from_slice(&body);
    while !bytes.len().is_multiple_of(4) {
        bytes.push(0);
    }
}

/// 设备 hub 连上 virtualization 服务时发的空报告：vendor defined usage page 0xff61
/// （小端）与 usage 0x5b，里面不带任何控件。
pub(crate) fn empty_virtualization_report() -> Vec<u8> {
    vec![0x81, 0x61, 0xff, 0x5b, 0x00, 0x00]
}

/// 打开 Indigo HID 服务。iOS 27+ 且已挂载开发者磁盘时可用。
pub(crate) async fn connect_indigo(tunnel: &dyn UserSpaceTunnel) -> CoreResult<IndigoClient> {
    let io = tunnel.connect_rsd_service(RsdServiceKind::Hid).await?;
    let socket: Box<dyn idevice::ReadWrite> = Box::new(IdeviceSharedRsdSocket(io));
    IndigoHidClient::from_stream(socket)
        .await
        .map_err(map_device_error)
}

/// 读取设备的屏幕信息（deviceinfo `getdisplayinfo`）。
pub(crate) async fn device_display_info(tunnel: &dyn UserSpaceTunnel) -> CoreResult<plist::Value> {
    tunnel
        .ensure_rsd_service(RsdServiceKind::DeviceInfo)
        .await?;
    let stream = tokio::time::timeout(
        DEVICEINFO_TIMEOUT,
        tunnel.connect_rsd_service(RsdServiceKind::DeviceInfo),
    )
    .await
    .map_err(|_| CoreError::Timeout("deviceinfo connect timed out".into()))??;
    let mut client = tokio::time::timeout(
        DEVICEINFO_TIMEOUT,
        ios_device_core::deviceinfo::DeviceInfoClient::connect_stream(
            stream,
            uuid::Uuid::new_v4().to_string(),
        ),
    )
    .await
    .map_err(|_| CoreError::Timeout("deviceinfo XPC handshake timed out".into()))?
    .map_err(|error| {
        CoreError::DeviceUnavailable(format!("deviceinfo XPC handshake failed: {error}"))
    })?;
    let output = tokio::time::timeout(DEVICEINFO_TIMEOUT, client.get_display_info())
        .await
        .map_err(|_| CoreError::Timeout("deviceinfo request timed out".into()))?
        .map_err(|error| CoreError::Backend(format!("deviceinfo request failed: {error}")))?;
    Ok(ios_device_core::deviceinfo::xpc_value_to_plist(&output))
}

/// 折叠机判定：内建屏多于一块（内屏和外屏都列出来）。
pub(crate) async fn is_foldable(tunnel: &dyn UserSpaceTunnel) -> CoreResult<bool> {
    let info = device_display_info(tunnel).await?;
    Ok(count_built_in_displays(&info) > 1)
}

/// 按压硬件按键，`hold` 为 `None` 时用按键自带的按住时长，返回时按键已抬起。
/// 设备没有该按键时忽略。
pub(crate) async fn press_button(
    client: &mut IndigoClient,
    button: Button,
    hold: Option<Duration>,
) -> CoreResult<Duration> {
    let (usage_page, usage_code, default_hold) = button.usage();
    let hold = hold.filter(|hold| !hold.is_zero()).unwrap_or(default_hold);
    client
        .send_button(usage_page, usage_code, ButtonState::Down)
        .await
        .map_err(map_device_error)?;
    tokio::time::sleep(hold).await;
    client
        .send_button(usage_page, usage_code, ButtonState::Up)
        .await
        .map_err(map_device_error)?;
    Ok(hold)
}

/// 原始 usage 按键（保留 `hid button <usage-page> <usage-code>` 的既有用法）。
pub(crate) async fn press_raw_button(
    client: &mut IndigoClient,
    usage_page: u64,
    usage_code: u64,
    hold: Duration,
) -> CoreResult<()> {
    client
        .send_button(usage_page, usage_code, ButtonState::Down)
        .await
        .map_err(map_device_error)?;
    tokio::time::sleep(hold).await;
    client
        .send_button(usage_page, usage_code, ButtonState::Up)
        .await
        .map_err(map_device_error)?;
    Ok(())
}

/// 拨动静音开关。位置只在连接保持期间有效；`hold` 是命令内保持连接的时长。
pub(crate) async fn set_mute_switch(
    client: &mut IndigoClient,
    silent: bool,
    hold: Duration,
) -> CoreResult<()> {
    // 开关位置的 wire 值就是 1（ring）/2（silent），与按键的 Down/Up 同值。
    let state = if silent {
        ButtonState::Up
    } else {
        ButtonState::Down
    };
    client
        .send_button(MUTE_SWITCH_USAGE_PAGE, MUTE_SWITCH_USAGE_CODE, state)
        .await
        .map_err(map_device_error)?;
    if !hold.is_zero() {
        tokio::time::sleep(hold).await;
    }
    Ok(())
}

/// 折叠设备到指定角度（0 合上 – 180 展平）。在用屏约半秒后跟随。
pub(crate) async fn set_hinge_angle(client: &mut IndigoClient, degrees: f64) -> CoreResult<()> {
    if !(HINGE_CLOSED..=HINGE_OPEN_FLAT).contains(&degrees) {
        return Err(CoreError::InvalidArgument(format!(
            "{degrees} degrees is outside 0 to 180"
        )));
    }
    client
        .send_vendor_defined(
            VIRTUALIZATION_USAGE_PAGE,
            VIRTUALIZATION_USAGE,
            0,
            encode_virtualization_control(HINGE_CONTROL, ControlValue::Range(degrees)),
        )
        .await
        .map_err(map_device_error)
}

/// 设置方向。非折叠机走 `devicecontrol` 并核对设备回报的方向；折叠机走方向选择器
/// （设备不应答，也不回报上次设置的方向）。
pub(crate) async fn set_orientation(
    client: &mut IndigoClient,
    tunnel: &dyn UserSpaceTunnel,
    orientation: Orientation,
    foldable: bool,
) -> CoreResult<Orientation> {
    if foldable {
        client
            .send_vendor_defined(
                VIRTUALIZATION_USAGE_PAGE,
                VIRTUALIZATION_USAGE,
                0,
                encode_virtualization_control(
                    ORIENTATION_CONTROL,
                    ControlValue::Enum(orientation.picker_name()),
                ),
            )
            .await
            .map_err(map_device_error)?;
        return Ok(orientation);
    }
    let reported = request_orientation(tunnel, orientation).await?;
    if reported != orientation {
        return Err(CoreError::Backend(format!(
            "asked for {}, the device is in {}",
            orientation.name(),
            reported.name()
        )));
    }
    Ok(reported)
}

async fn request_orientation(
    tunnel: &dyn UserSpaceTunnel,
    orientation: Orientation,
) -> CoreResult<Orientation> {
    let mut client = connect_device_control(tunnel).await?;
    let mut change = Dictionary::new();
    change.insert(
        "_0".into(),
        XPCObject::String(orientation.device_control_name().into()),
    );
    let mut payload = Dictionary::new();
    payload.insert("changeOrientation".into(), XPCObject::Dictionary(change));
    let mut message = Dictionary::new();
    message.insert(
        "featureIdentifier".into(),
        XPCObject::String(ORIENTATION_FEATURE_IDENTIFIER.into()),
    );
    message.insert(
        "messageType".into(),
        XPCObject::String("OrientationRequest".into()),
    );
    message.insert("payload".into(), XPCObject::Dictionary(payload));
    client
        .send_object(message, true)
        .await
        .map_err(map_device_error)?;
    let reply = client.recv().await.map_err(map_device_error)?;
    let reply = reply
        .as_dictionary()
        .ok_or_else(|| CoreError::Backend(format!("unexpected devicecontrol reply: {reply:?}")))?;
    parse_orientation_reply(reply)
}

fn parse_orientation_reply(reply: &plist::Dictionary) -> CoreResult<Orientation> {
    let name = reply
        .get("currentDeviceNonFlatOrientation")
        .and_then(plist::Value::as_string)
        .ok_or_else(|| CoreError::Backend(format!("unexpected devicecontrol reply: {reply:?}")))?;
    Orientation::from_device_control_name(name).ok_or_else(|| {
        CoreError::Backend(format!(
            "unexpected orientation {name:?} in devicecontrol reply"
        ))
    })
}

/// 折叠机重启后，方向选择器在下发过空 virtualization 报告并设置一次铰链之前不起作用
/// （设备 hub 连上时就是这么做的；手工折叠不算）。这里把铰链设成设备当前依据的角度，
/// 让铰链与在用屏保持不变。返回设置的铰链角度。
pub(crate) async fn unstick_orientation(
    client: &mut IndigoClient,
    tunnel: &dyn UserSpaceTunnel,
) -> CoreResult<f64> {
    let degrees = unstick_angle(tunnel).await?;
    send_empty_virtualization_report(tunnel).await?;
    set_hinge_angle(client, degrees).await?;
    Ok(degrees)
}

async fn unstick_angle(tunnel: &dyn UserSpaceTunnel) -> CoreResult<f64> {
    let read = read_hinge_angle(tunnel).await;
    let displays = device_display_info(tunnel).await;
    match (read, displays) {
        (Err(read_error), Err(display_error)) => Err(CoreError::DeviceUnavailable(format!(
            "cannot read the hinge angle ({read_error}) or the displays ({display_error})"
        ))),
        (Ok(read), Err(_)) => Ok(clamp_hinge_angle(read)),
        (Err(_), Ok(displays)) => Ok(if inner_display_in_use(&displays) {
            HINGE_OPEN_FLAT
        } else {
            HINGE_CLOSED
        }),
        (Ok(read), Ok(displays)) => Ok(hinge_angle_in_use(read, &displays).0),
    }
}

async fn send_empty_virtualization_report(tunnel: &dyn UserSpaceTunnel) -> CoreResult<()> {
    let io = tunnel
        .connect_rsd_service(RsdServiceKind::UniversalHid)
        .await?;
    let socket: Box<dyn idevice::ReadWrite> = Box::new(IdeviceSharedRsdSocket(io));
    let mut client = UniversalHidServiceClient::from_stream(socket)
        .await
        .map_err(map_device_error)?;
    client
        .send_report(VIRTUALIZATION_SERVICE_ID, empty_virtualization_report())
        .await
        .map_err(map_device_error)?;
    // 与 hid 服务一样，连接立刻关闭会丢掉最后一条消息。
    tokio::time::sleep(CLOSE_GRACE).await;
    Ok(())
}

/// 读取折叠机铰链角度（度，0 合上 – 180 展平）：订阅设备 hub 跟随的铰链更新，第一条
/// 就是当前角度。5 秒内没有更新（如无铰链设备）报错。
///
/// 订阅无法结束，所以独占一条 deviceinfo 连接。
pub(crate) async fn read_hinge_angle(tunnel: &dyn UserSpaceTunnel) -> CoreResult<f64> {
    let side_channel = uuid::Uuid::new_v4();
    let io = tunnel
        .connect_rsd_service(RsdServiceKind::DeviceInfo)
        .await?;
    let mut client = RemoteXpcClient::new(IdeviceSharedRsdSocket(io))
        .await
        .map_err(map_device_error)?;
    client.do_handshake().await.map_err(map_device_error)?;
    client
        .send_object(hinge_stream_request(side_channel), true)
        .await
        .map_err(map_device_error)?;

    let deadline = tokio::time::Instant::now() + HINGE_ANGLE_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(CoreError::Timeout(format!(
                "the device did not report its hinge within {}s",
                HINGE_ANGLE_TIMEOUT.as_secs()
            )));
        }
        let message = tokio::time::timeout(remaining, client.recv_root())
            .await
            .map_err(|_| {
                CoreError::Timeout(format!(
                    "the device did not report its hinge within {}s",
                    HINGE_ANGLE_TIMEOUT.as_secs()
                ))
            })?
            .map_err(map_device_error)?;
        if let Some(degrees) = hinge_angle_in_message(&message, &side_channel.to_string())? {
            return Ok(degrees);
        }
    }
}

/// 铰链角度读数与在用屏校验后的结果（go-ios `Controls.HingeAngle`）。
pub(crate) async fn read_hinge_angle_in_use(tunnel: &dyn UserSpaceTunnel) -> CoreResult<f64> {
    let read = read_hinge_angle(tunnel).await?;
    match device_display_info(tunnel).await {
        // 拿不到屏幕信息时只有读数。
        Err(_) => Ok(clamp_hinge_angle(read)),
        Ok(displays) => Ok(hinge_angle_in_use(read, &displays).0),
    }
}

fn hinge_stream_request(side_channel: uuid::Uuid) -> Dictionary {
    let mut converter = Dictionary::new();
    converter.insert("coefficient".into(), XPCObject::Double(1.0));
    converter.insert("constant".into(), XPCObject::Double(0.0));
    let mut unit = Dictionary::new();
    unit.insert("converter".into(), XPCObject::Dictionary(converter));
    unit.insert("symbol".into(), XPCObject::String("°".into()));
    let mut threshold = Dictionary::new();
    threshold.insert("unit".into(), XPCObject::Dictionary(unit));
    threshold.insert("value".into(), XPCObject::Double(0.01));
    let mut actual_input = Dictionary::new();
    actual_input.insert("changeThreshold".into(), XPCObject::Dictionary(threshold));
    // 50 ms，按秒 + 阿秒两段给出，与设备 hub 的请求一致。
    actual_input.insert(
        "updateInterval".into(),
        XPCObject::Array(vec![
            XPCObject::Int64(0),
            XPCObject::UInt64(50_000_000_000_000_000),
        ]),
    );
    let mut stream_proxy = Dictionary::new();
    stream_proxy.insert("sideChannel".into(), XPCObject::Uuid(side_channel));
    let mut input = Dictionary::new();
    input.insert("actualInput".into(), XPCObject::Dictionary(actual_input));
    input.insert("streamProxy".into(), XPCObject::Dictionary(stream_proxy));

    let mut request = Dictionary::new();
    request.insert(
        "CoreDevice.CoreDeviceDDIProtocolVersion".into(),
        XPCObject::Int64(2),
    );
    request.insert(
        "CoreDevice.action".into(),
        XPCObject::Dictionary(Dictionary::new()),
    );
    request.insert(
        "CoreDevice.actionIdentifier".into(),
        XPCObject::String(HINGE_ANGLE_ACTION.into()),
    );
    request.insert(
        "CoreDevice.coreDeviceVersion".into(),
        XPCObject::Dictionary(core_device_version()),
    );
    request.insert(
        "CoreDevice.deviceIdentifier".into(),
        XPCObject::String(uuid::Uuid::new_v4().to_string()),
    );
    request.insert(
        "CoreDevice.featureIdentifier".into(),
        XPCObject::String(MONITOR_MOTION_FEATURE_IDENTIFIER.into()),
    );
    request.insert("CoreDevice.input".into(), XPCObject::Dictionary(input));
    request.insert(
        "CoreDevice.invocationIdentifier".into(),
        XPCObject::String(uuid::Uuid::new_v4().to_string()),
    );
    request
}

fn core_device_version() -> Dictionary {
    let mut version = Dictionary::new();
    version.insert(
        "components".into(),
        XPCObject::Array(vec![XPCObject::UInt64(629), XPCObject::UInt64(3)]),
    );
    version.insert("originalComponentsCount".into(), XPCObject::Int64(2));
    version.insert("stringValue".into(), XPCObject::String("629.3".into()));
    version
}

/// 从一条侧信道消息里取铰链角度。不是本侧信道的消息返回 `None`；是本信道但没有
/// 有效角度则报错（go-ios `hingeAngleIn`）。取 `mechanicalAngle`（铰链真实位置），
/// 另一个 `angle` 在移动时滞后一步。
fn hinge_angle_in_message(message: &plist::Value, side_channel: &str) -> CoreResult<Option<f64>> {
    let Some(message) = message.as_dictionary() else {
        return Ok(None);
    };
    let identifier = message
        .get("XPCSideChannel.uniqueIdentifier")
        .and_then(plist::Value::as_string);
    if !identifier.is_some_and(|identifier| identifier.eq_ignore_ascii_case(side_channel)) {
        return Ok(None);
    }
    let update = message
        .get("CoreDevice.XPCMessageKey.sideChannelStatus")
        .and_then(plist::Value::as_dictionary)
        .and_then(|status| status.get("pushing"))
        .and_then(plist::Value::as_dictionary)
        .and_then(|pushing| pushing.get("elements"))
        .and_then(plist::Value::as_array)
        .and_then(|elements| elements.last())
        .and_then(plist::Value::as_dictionary)
        .ok_or_else(|| {
            CoreError::Backend("the hinge side channel carried no angle update".into())
        })?;
    if update
        .get("isAngleValid")
        .and_then(plist::Value::as_boolean)
        != Some(true)
    {
        return Err(CoreError::Backend(
            "the device reports no valid hinge angle".into(),
        ));
    }
    let angle = update
        .get("mechanicalAngle")
        .and_then(plist::Value::as_dictionary)
        .and_then(|angle| angle.get("value"))
        .map(plist_number)
        .ok_or_else(|| CoreError::Backend("the hinge update carried no angle value".into()))?;
    Ok(Some(angle))
}

async fn connect_device_control(
    tunnel: &dyn UserSpaceTunnel,
) -> CoreResult<RemoteXpcClient<IdeviceSharedRsdSocket>> {
    let io = tunnel
        .connect_rsd_service(RsdServiceKind::DeviceControl)
        .await?;
    let mut client = RemoteXpcClient::new(IdeviceSharedRsdSocket(io))
        .await
        .map_err(map_device_error)?;
    client.do_handshake().await.map_err(map_device_error)?;
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(
        width: u64,
        height: u64,
        external: bool,
        backlight: &str,
        active: bool,
    ) -> plist::Value {
        plist::Value::Dictionary(plist::Dictionary::from_iter([
            ("external".to_string(), plist::Value::Boolean(external)),
            (
                "backlightState".to_string(),
                plist::Value::String(backlight.to_string()),
            ),
            ("active".to_string(), plist::Value::Boolean(active)),
            (
                "bounds".to_string(),
                plist::Value::Array(vec![
                    plist::Value::Array(vec![
                        plist::Value::Integer(0u64.into()),
                        plist::Value::Integer(0u64.into()),
                    ]),
                    plist::Value::Array(vec![
                        plist::Value::Integer(width.into()),
                        plist::Value::Integer(height.into()),
                    ]),
                ]),
            ),
        ]))
    }

    fn displays(entries: Vec<plist::Value>) -> plist::Value {
        plist::Value::Dictionary(plist::Dictionary::from_iter([(
            "displays".to_string(),
            plist::Value::Array(entries),
        )]))
    }

    #[test]
    fn buttons_use_go_ios_usage_codes_and_holds() {
        assert_eq!(Button::Home.usage(), (0x0c, 0x40, Duration::from_millis(1)));
        assert_eq!(
            Button::VolumeUp.usage(),
            (0x0c, 0xe9, Duration::from_millis(250))
        );
        assert_eq!(
            Button::VolumeDown.usage(),
            (0x0c, 0xea, Duration::from_millis(250))
        );
        assert_eq!(
            Button::Lock.usage(),
            (0x0c, 0x30, Duration::from_millis(250))
        );
        assert_eq!(
            Button::CameraControl.usage(),
            (0xff00, 0x66, Duration::from_millis(250))
        );
        assert_eq!(Button::Action.usage(), (0x0b, 0x2d, Duration::from_secs(1)));
    }

    #[test]
    fn button_and_orientation_names_parse_case_insensitively() {
        assert_eq!(Button::parse("VolumeUp"), Some(Button::VolumeUp));
        assert_eq!(Button::parse("volumeup"), Some(Button::VolumeUp));
        assert_eq!(Button::parse("nope"), None);
        assert_eq!(
            Orientation::parse("landscapeLeft"),
            Some(Orientation::LandscapeLeft)
        );
        assert_eq!(Orientation::parse("portrait"), Some(Orientation::Portrait));
        assert_eq!(Orientation::parse("sideways"), None);
    }

    #[test]
    fn orientation_keeps_three_spellings_apart() {
        assert_eq!(Orientation::LandscapeLeft.name(), "landscapeleft");
        assert_eq!(
            Orientation::LandscapeLeft.device_control_name(),
            "landscapeLeft"
        );
        assert_eq!(Orientation::LandscapeLeft.picker_name(), "landscape-left");
        assert_eq!(Orientation::PortraitUpsideDown.picker_name(), "pud");
    }

    #[test]
    fn edge_names_cover_every_digitizer_edge() {
        assert_eq!(parse_edge("top"), Some(DigitizerEdge::Top));
        assert_eq!(parse_edge("LEFT"), Some(DigitizerEdge::Left));
        assert_eq!(parse_edge("bottom"), Some(DigitizerEdge::Bottom));
        assert_eq!(parse_edge("right"), Some(DigitizerEdge::Right));
        assert_eq!(parse_edge("none"), Some(DigitizerEdge::None));
        assert_eq!(parse_edge("corner"), None);
    }

    #[test]
    fn hinge_presets_match_go_ios_angles() {
        assert_eq!(hinge_preset("close"), Some(0.0));
        assert_eq!(hinge_preset("halfopen"), Some(130.0));
        assert_eq!(hinge_preset("open"), Some(180.0));
        assert_eq!(hinge_preset("45"), None);
    }

    #[test]
    fn virtualization_report_is_the_go_ios_empty_one() {
        assert_eq!(
            empty_virtualization_report(),
            vec![0x81, 0x61, 0xff, 0x5b, 0x00, 0x00]
        );
    }

    #[test]
    fn virtualization_hinge_payload_matches_go_ios_bytes() {
        // go-ios `encodeVirtualizationControl("hinge-slider-control", "range", 130)`：
        // 头 + provider/source/type/value 四对键值，最后是 double 值。
        let encoded = encode_virtualization_control(HINGE_CONTROL, ControlValue::Range(130.0));
        assert_eq!(&encoded[..8], &VIRTUALIZATION_HEADER);
        assert!(
            encoded
                .windows(4)
                .any(|window| window == &[0x3f, 0, 0, 0x84][..])
        );
        assert_eq!(&encoded[encoded.len() - 8..], &130.0f64.to_le_bytes());
        assert_eq!(encoded.len() % 4, 0);
        let text = String::from_utf8_lossy(&encoded);
        assert!(text.contains("provider"));
        assert!(text.contains("com.apple.Virtualization.VirtualMachines"));
        assert!(text.contains("hinge-slider-control"));
        assert!(text.contains("range"));
    }

    fn hex_bytes(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&text[index..index + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn virtualization_payload_matches_go_ios_golden_bytes() {
        // 用 go-ios `ios/hid/virtualization.go` 的同源算法离线复算的字节。
        assert_eq!(
            encode_virtualization_control(HINGE_CONTROL, ControlValue::Range(130.0)),
            hex_bytes(concat!(
                "d3000000040000810900000870726f766964657200000000",
                "28000009636f6d2e6170706c652e5669727475616c697a6174696f6e2e5669727475616c4d616368696e6573",
                "07000008736f757263650000",
                "1400000968696e67652d736c696465722d636f6e74726f6c",
                "050000087479706500000000",
                "0500000972616e6765000000",
                "0600000876616c7565000000",
                "3f0000840000000000406040",
            ))
        );
        assert_eq!(
            encode_virtualization_control(
                ORIENTATION_CONTROL,
                ControlValue::Enum("landscape-left")
            ),
            hex_bytes(concat!(
                "d3000000040000810900000870726f766964657200000000",
                "28000009636f6d2e6170706c652e5669727475616c697a6174696f6e2e5669727475616c4d616368696e6573",
                "07000008736f757263650000",
                "1a0000096f7269656e746174696f6e2d7069636b65722d636f6e74726f6c0000",
                "050000087479706500000000",
                "04000009656e756d",
                "0600000876616c7565000000",
                "0e0000896c616e6473636170652d6c6566740000",
            ))
        );
    }

    #[test]
    fn virtualization_orientation_payload_ends_with_enum_string() {
        let encoded = encode_virtualization_control(
            ORIENTATION_CONTROL,
            ControlValue::Enum("landscape-left"),
        );
        assert!(encoded.len().is_multiple_of(4));
        // 最后一个值是 0x89（string | last）头的字符串。
        let text = String::from_utf8_lossy(&encoded);
        assert!(text.contains("orientation-picker-control"));
        assert!(text.contains("enum"));
        // 14 字节字符串 + 4 字节头 = 18，补齐到 4 的倍数 → 2 个 0。
        assert!(text.ends_with("landscape-left\0\0"));
    }

    #[test]
    fn mute_switch_positions_share_button_wire_values() {
        // ring=1、silent=2 与 ButtonState::Down/Up 的 wire 值相同。
        assert_eq!(ButtonState::Down.raw(), 1);
        assert_eq!(ButtonState::Up.raw(), 2);
    }

    #[test]
    fn foldable_needs_more_than_one_built_in_display() {
        let phone = displays(vec![display(1290, 2796, false, "activeOn", true)]);
        assert_eq!(count_built_in_displays(&phone), 1);
        let duo = displays(vec![
            display(1080, 2400, false, "off", false),
            display(1810, 2400, false, "activeOn", true),
        ]);
        assert_eq!(count_built_in_displays(&duo), 2);
        assert!(
            count_built_in_displays(&displays(vec![
                display(1290, 2796, false, "activeOn", true),
                display(1920, 1080, true, "activeOn", true),
            ])) == 1
        );
    }

    #[test]
    fn inner_display_is_the_largest_lit_built_in_one() {
        let open = displays(vec![
            display(1080, 2400, false, "off", false),
            display(1810, 2400, false, "activeOn", true),
        ]);
        assert!(inner_display_in_use(&open));
        let closed = displays(vec![
            display(1080, 2400, false, "activeOn", true),
            display(1810, 2400, false, "off", false),
        ]);
        assert!(!inner_display_in_use(&closed));
        // 两块屏背光都亮时 rank 相同（backlight 2 + active 0/1）：内屏 active 才取内屏。
        let inner_active = displays(vec![
            display(1080, 2400, false, "activeOn", false),
            display(1810, 2400, false, "activeOn", true),
        ]);
        assert!(inner_display_in_use(&inner_active));
        // 外屏 active、内屏不 active：go-ios 的 rank 让外屏胜出，即使内屏更大。
        let cover_active = displays(vec![
            display(1080, 2400, false, "activeOn", true),
            display(1810, 2400, false, "activeOn", false),
        ]);
        assert!(!inner_display_in_use(&cover_active));
    }

    #[test]
    fn hinge_angle_is_checked_against_the_display_in_use() {
        let open = displays(vec![
            display(1080, 2400, false, "off", false),
            display(1810, 2400, false, "activeOn", true),
        ]);
        let closed = displays(vec![
            display(1080, 2400, false, "activeOn", true),
            display(1810, 2400, false, "off", false),
        ]);
        assert_eq!(hinge_angle_in_use(150.0, &open), (150.0, true));
        assert_eq!(hinge_angle_in_use(0.0, &open), (180.0, false));
        assert_eq!(hinge_angle_in_use(45.0, &closed), (45.0, true));
        assert_eq!(hinge_angle_in_use(180.0, &closed), (0.0, false));
        // 读数超界（合上的 Duo 略低于 0）先夹紧。
        assert_eq!(hinge_angle_in_use(-3.0, &closed), (0.0, true));
        assert_eq!(clamp_hinge_angle(200.0), 180.0);
    }

    #[test]
    fn hinge_updates_are_matched_by_side_channel() {
        let side_channel = "11111111-2222-3333-4444-555555555555";
        let mut angle = plist::Dictionary::new();
        angle.insert("value".to_string(), plist::Value::Real(137.5));
        let mut update = plist::Dictionary::new();
        update.insert("isAngleValid".to_string(), plist::Value::Boolean(true));
        update.insert(
            "mechanicalAngle".to_string(),
            plist::Value::Dictionary(angle),
        );
        let mut pushing = plist::Dictionary::new();
        pushing.insert(
            "elements".to_string(),
            plist::Value::Array(vec![plist::Value::Dictionary(update)]),
        );
        let mut status = plist::Dictionary::new();
        status.insert("pushing".to_string(), plist::Value::Dictionary(pushing));
        let mut message = plist::Dictionary::new();
        message.insert(
            "XPCSideChannel.uniqueIdentifier".to_string(),
            plist::Value::String(side_channel.to_uppercase()),
        );
        message.insert(
            "CoreDevice.XPCMessageKey.sideChannelStatus".to_string(),
            plist::Value::Dictionary(status),
        );
        let message = plist::Value::Dictionary(message);
        assert_eq!(
            hinge_angle_in_message(&message, side_channel).unwrap(),
            Some(137.5)
        );

        let mut other = plist::Dictionary::new();
        other.insert(
            "XPCSideChannel.uniqueIdentifier".to_string(),
            plist::Value::String("another".into()),
        );
        assert_eq!(
            hinge_angle_in_message(&plist::Value::Dictionary(other), side_channel).unwrap(),
            None
        );
    }

    #[test]
    fn hinge_update_without_a_valid_angle_is_an_error() {
        let side_channel = "side";
        let mut update = plist::Dictionary::new();
        update.insert("isAngleValid".to_string(), plist::Value::Boolean(false));
        let mut pushing = plist::Dictionary::new();
        pushing.insert(
            "elements".to_string(),
            plist::Value::Array(vec![plist::Value::Dictionary(update)]),
        );
        let mut status = plist::Dictionary::new();
        status.insert("pushing".to_string(), plist::Value::Dictionary(pushing));
        let mut message = plist::Dictionary::new();
        message.insert(
            "XPCSideChannel.uniqueIdentifier".to_string(),
            plist::Value::String(side_channel.into()),
        );
        message.insert(
            "CoreDevice.XPCMessageKey.sideChannelStatus".to_string(),
            plist::Value::Dictionary(status),
        );
        assert!(hinge_angle_in_message(&plist::Value::Dictionary(message), side_channel).is_err());
    }

    #[test]
    fn devicecontrol_reply_parses_the_non_flat_orientation() {
        let mut reply = plist::Dictionary::new();
        reply.insert(
            "currentDeviceNonFlatOrientation".to_string(),
            plist::Value::String("landscapeLeft".into()),
        );
        assert_eq!(
            parse_orientation_reply(&reply).unwrap(),
            Orientation::LandscapeLeft
        );
        let mut unknown = plist::Dictionary::new();
        unknown.insert(
            "currentDeviceNonFlatOrientation".to_string(),
            plist::Value::String("sideways".into()),
        );
        assert!(parse_orientation_reply(&unknown).is_err());
    }
}
