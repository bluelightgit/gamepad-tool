//! GameInput/GIP 原始报告遥测。
//!
//! GameInput 没有作为 Rust crate 的稳定绑定，这里只声明用于读取原始报告的
//! 最小 Nano-COM ABI，并在运行时加载 `gameinput.dll`/GameInput Redistributable。
//! 运行库不存在、版本不支持原始报告或某个调用失败时，整个 provider 只返回空
//! 遥测，不影响 WGI、XInput 和 Raw Input 主链路。

#[cfg(windows)]
mod platform {
    use crate::raw_input::{RawInputRate, RawInputSource};
    use anyhow::{anyhow, Result};
    use log::{info, warn};
    use std::collections::HashMap;
    use std::ffi::{c_char, c_void, CStr};
    use std::mem::{transmute, transmute_copy};
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    const GAME_INPUT_KIND_RAW_DEVICE_REPORT: u32 = 0x0000_0001;
    const GAME_INPUT_INITIALIZE_EXPORT: &[u8] = b"GameInputInitialize\0";
    const GAME_INPUT_CREATE_EXPORT: &[u8] = b"GameInputCreate\0";
    // GameInput v3 current header: IUnknown occupies slots 0..=2.
    const GAME_INPUT_REGISTER_READING_CALLBACK_SLOT: usize = 7;
    const GAME_INPUT_UNREGISTER_CALLBACK_SLOT: usize = 12;
    const GAME_INPUT_STOP_CALLBACK_SLOT: usize = 11;
    const GAME_INPUT_READING_GET_TIMESTAMP_SLOT: usize = 4;
    const GAME_INPUT_READING_GET_DEVICE_SLOT: usize = 5;
    const GAME_INPUT_READING_GET_RAW_REPORT_SLOT: usize = 20;
    const GAME_INPUT_DEVICE_GET_DEVICE_INFO_SLOT: usize = 3;
    const GAME_INPUT_RAW_REPORT_RELEASE_SLOT: usize = 2;
    const GAME_INPUT_DEVICE_RELEASE_SLOT: usize = 2;
    const GAME_INPUT_RELEASE_SLOT: usize = 2;

    #[repr(C)]
    struct GameInputObject {
        vtable: *const *const c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct GameInputGuid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // IID_IGameInput from the official GameInput v3 header.
    const IID_GAME_INPUT: GameInputGuid = GameInputGuid {
        data1: 0x20efc1c7,
        data2: 0x5d9a,
        data3: 0x43ba,
        data4: [0xb2, 0x6f, 0xb8, 0x07, 0xfa, 0x48, 0x60, 0x9c],
    };

    type GameInput = GameInputObject;
    type GameInputReading = GameInputObject;
    type GameInputDevice = GameInputObject;
    type GameInputRawDeviceReport = GameInputObject;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct GameInputUsage {
        page: u16,
        id: u16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct GameInputVersion {
        major: u16,
        minor: u16,
        build: u16,
        revision: u16,
    }

    /// GameInput v3 `GameInputDeviceInfo` 的固定前缀。
    ///
    /// 这里只读到 `pnp_path`，其后的变长能力指针不需要解引用；前缀布局仍
    /// 按官方结构完整保留，避免在 x64 上读取错位的 UTF-8 指针。
    #[repr(C)]
    struct GameInputDeviceInfo {
        vendor_id: u16,
        product_id: u16,
        revision_number: u16,
        usage: GameInputUsage,
        hardware_version: GameInputVersion,
        firmware_version: GameInputVersion,
        device_id: [u8; 32],
        device_root_id: [u8; 32],
        device_family: u32,
        supported_input: u32,
        supported_rumble_motors: u32,
        supported_system_buttons: u32,
        container_id: [u8; 16],
        display_name: *const c_char,
        pnp_path: *const c_char,
    }

    type GameInputInitializeFn =
        unsafe extern "system" fn(*const GameInputGuid, *mut *mut c_void) -> i32;
    type GameInputCreateFn = unsafe extern "system" fn(*mut *mut GameInput) -> i32;
    type QueryInterfaceFn =
        unsafe extern "system" fn(*mut GameInput, *const GameInputGuid, *mut *mut c_void) -> i32;
    type GameInputReadingCallback =
        unsafe extern "system" fn(u64, *mut c_void, *mut GameInputReading);
    type RegisterReadingCallbackFn = unsafe extern "system" fn(
        *mut GameInput,
        *mut GameInputDevice,
        u32,
        *mut c_void,
        GameInputReadingCallback,
        *mut u64,
    ) -> i32;
    type UnregisterCallbackFn = unsafe extern "system" fn(*mut GameInput, u64) -> u8;
    type StopCallbackFn = unsafe extern "system" fn(*mut GameInput, u64);
    type ReadingGetTimestampFn = unsafe extern "system" fn(*mut GameInputReading) -> u64;
    type ReadingGetDeviceFn =
        unsafe extern "system" fn(*mut GameInputReading, *mut *mut GameInputDevice);
    type ReadingGetRawReportFn =
        unsafe extern "system" fn(*mut GameInputReading, *mut *mut GameInputRawDeviceReport) -> u8;
    type DeviceGetDeviceInfoFn =
        unsafe extern "system" fn(*mut GameInputDevice, *mut *const GameInputDeviceInfo) -> i32;
    type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;

    #[derive(Clone)]
    struct GameInputDeviceIdentity {
        vendor_id: Option<u16>,
        product_id: Option<u16>,
        usage_page: Option<u16>,
        usage: Option<u16>,
        device_path: String,
        display_name: String,
    }

    #[derive(Clone, Hash, PartialEq, Eq)]
    enum GameInputDeviceKey {
        /// GameInput 为每个逻辑设备提供的稳定 256 位 ID。
        Id([u8; 32]),
        /// 旧运行库没有有效 deviceId 时使用 PnP path。
        Path(String),
        /// 最后的进程内回退，仅在设备信息没有任何身份字段时使用。
        Pointer(usize),
    }

    struct GameInputDeviceCounter {
        identity: GameInputDeviceIdentity,
        report_count: AtomicU64,
    }

    impl GameInputDeviceCounter {
        fn new(identity: GameInputDeviceIdentity) -> Self {
            Self {
                identity,
                report_count: AtomicU64::new(0),
            }
        }

        fn take_rate(&self, elapsed: Duration) -> RawInputRate {
            let report_count = self.report_count.swap(0, Ordering::AcqRel);
            let seconds = elapsed.as_secs_f64();
            RawInputRate {
                source: RawInputSource::GameInput,
                vendor_id: self.identity.vendor_id,
                product_id: self.identity.product_id,
                usage_page: self.identity.usage_page,
                usage: self.identity.usage,
                report_hz: (report_count > 0 && seconds > 0.0)
                    .then_some(report_count as f64 / seconds),
                report_count,
                // GameInput callback是一条原始报告一条回调，不存在 Raw Input
                // 消息合并字段；这两个计数保持可比较但不伪造批处理信息。
                message_count: report_count,
                batched_report_count: 0,
                device_path: self.identity.device_path.clone(),
            }
        }
    }

    struct GameInputShared {
        stop: AtomicBool,
        counters: Mutex<HashMap<GameInputDeviceKey, Arc<GameInputDeviceCounter>>>,
        /// 同一个 GameInput 设备在回调期间通常复用同一个接口指针；缓存指针到
        /// 稳定设备键，避免每份报告都重新读取并分配设备名称/PnP 路径。
        device_keys: Mutex<HashMap<usize, GameInputDeviceKey>>,
    }

    impl GameInputShared {
        fn new() -> Self {
            Self {
                stop: AtomicBool::new(false),
                counters: Mutex::new(HashMap::new()),
                device_keys: Mutex::new(HashMap::new()),
            }
        }

        fn process_reading(&self, reading: *mut GameInputReading) {
            if reading.is_null() {
                return;
            }

            // 只有成功取得 raw report 才计数；普通的 GameInput state reading
            // 不会被误算成原始报告。
            let mut raw_report = null_mut();
            let has_raw_report = unsafe {
                let get_raw_report: ReadingGetRawReportFn =
                    vtable_method(reading, GAME_INPUT_READING_GET_RAW_REPORT_SLOT);
                get_raw_report(reading, &mut raw_report) != 0
            };
            if !has_raw_report || raw_report.is_null() {
                return;
            }

            let _timestamp = unsafe {
                let get_timestamp: ReadingGetTimestampFn =
                    vtable_method(reading, GAME_INPUT_READING_GET_TIMESTAMP_SLOT);
                get_timestamp(reading)
            };

            let mut device = null_mut();
            unsafe {
                let get_device: ReadingGetDeviceFn =
                    vtable_method(reading, GAME_INPUT_READING_GET_DEVICE_SLOT);
                get_device(reading, &mut device);
            }

            if let Some(device) = (!device.is_null()).then_some(device) {
                self.record_device_report(device);
                unsafe { release_object(device, GAME_INPUT_DEVICE_RELEASE_SLOT) };
            }

            // 时间戳用于确保 ABI 的 GetTimestamp 可调用且便于诊断；速率按
            // 统计窗口计数计算，避免设备时钟单位/回绕影响窗口结果。GetRawReport
            // 和 GetDevice 返回带引用的 COM 对象，处理完成后释放本次输出引用。
            unsafe { release_object(raw_report, GAME_INPUT_RAW_REPORT_RELEASE_SLOT) };
        }

        fn record_device_report(&self, device: *mut GameInputDevice) {
            let device_pointer = device as usize;
            let cached_key = self
                .device_keys
                .lock()
                .ok()
                .and_then(|keys| keys.get(&device_pointer).cloned());
            if let Some(key) = cached_key {
                if let Ok(counters) = self.counters.lock() {
                    if let Some(counter) = counters.get(&key) {
                        counter.report_count.fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                }
            }

            let Some((key, identity)) = (unsafe { device_identity(device) }) else {
                return;
            };
            if let Ok(mut counters) = self.counters.lock() {
                let counter = counters.entry(key.clone()).or_insert_with(|| {
                    info!(
                        "GameInput 原始设备: vid={:?} pid={:?} usage={:?}:{:?} name={} path={}",
                        identity.vendor_id,
                        identity.product_id,
                        identity.usage_page,
                        identity.usage,
                        identity.display_name,
                        identity.device_path,
                    );
                    Arc::new(GameInputDeviceCounter::new(identity))
                });
                counter.report_count.fetch_add(1, Ordering::Relaxed);
            }
            if let Ok(mut keys) = self.device_keys.lock() {
                keys.insert(device_pointer, key);
            }
        }
    }

    #[derive(Clone)]
    pub struct GameInputTelemetry {
        shared: Arc<GameInputShared>,
    }

    impl GameInputTelemetry {
        pub fn snapshot_rates(&self, elapsed: Duration) -> Vec<RawInputRate> {
            let Ok(counters) = self.shared.counters.lock() else {
                return Vec::new();
            };
            let rates = counters
                .values()
                .map(|counter| counter.take_rate(elapsed))
                .collect();
            drop(counters);
            // 设备热插拔后 COM 指针可能被复用；每个统计窗口重新确认一次身份，
            // 既避免陈旧映射，也不让高频回调反复分配字符串。
            if let Ok(mut keys) = self.shared.device_keys.lock() {
                keys.clear();
            }
            rates
        }
    }

    pub struct GameInputMonitor {
        shared: Arc<GameInputShared>,
        thread: Option<JoinHandle<()>>,
    }

    impl GameInputMonitor {
        pub fn new() -> Self {
            Self {
                shared: Arc::new(GameInputShared::new()),
                thread: None,
            }
        }

        pub fn telemetry(&self) -> GameInputTelemetry {
            GameInputTelemetry {
                shared: Arc::clone(&self.shared),
            }
        }

        pub fn start(&mut self) -> Result<()> {
            if self.thread.is_some() {
                return Ok(());
            }
            self.shared.stop.store(false, Ordering::Release);
            if let Ok(mut counters) = self.shared.counters.lock() {
                counters.clear();
            }
            if let Ok(mut keys) = self.shared.device_keys.lock() {
                keys.clear();
            }

            let shared = Arc::clone(&self.shared);
            let (ready_tx, ready_rx) = mpsc::sync_channel(1);
            let handle = thread::Builder::new()
                .name("gamepad-game-input".into())
                .spawn(move || game_input_thread(shared, ready_tx))
                .map_err(|error| anyhow!("创建 GameInput 线程失败: {error}"))?;

            match ready_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(())) => {
                    self.thread = Some(handle);
                    Ok(())
                }
                Ok(Err(error)) => {
                    self.shared.stop.store(true, Ordering::Release);
                    let _ = handle.join();
                    Err(anyhow!(error))
                }
                Err(error) => {
                    self.shared.stop.store(true, Ordering::Release);
                    let _ = handle.join();
                    Err(anyhow!("等待 GameInput 初始化失败: {error}"))
                }
            }
        }

        pub fn stop(&mut self) {
            self.shared.stop.store(true, Ordering::Release);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    impl Drop for GameInputMonitor {
        fn drop(&mut self) {
            self.stop();
        }
    }

    struct GameInputCallbackContext {
        shared: Arc<GameInputShared>,
    }

    struct GameInputRuntime {
        module: HMODULE,
        game_input: *mut GameInput,
        callback_token: u64,
        context: *mut GameInputCallbackContext,
    }

    fn game_input_thread(
        shared: Arc<GameInputShared>,
        ready_tx: mpsc::SyncSender<Result<(), String>>,
    ) {
        let runtime = match unsafe { register_callback(Arc::clone(&shared)) } {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = ready_tx.send(Err(error.to_string()));
                return;
            }
        };

        let _ = ready_tx.send(Ok(()));
        while !shared.stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(10));
        }

        unsafe { unregister_callback(runtime) };
    }

    unsafe fn register_callback(shared: Arc<GameInputShared>) -> Result<GameInputRuntime> {
        let module =
            load_game_input_module().ok_or_else(|| anyhow!("未找到支持 GameInput v3 的运行库"))?;
        let mut game_input: *mut GameInput = null_mut();
        let hr = unsafe { create_game_input(module, &mut game_input) };
        if hr < 0 || game_input.is_null() {
            unsafe { FreeLibrary(module) };
            return Err(anyhow!(
                "GameInput v3 初始化失败: HRESULT=0x{:08X}",
                hr as u32
            ));
        }

        let context = Box::into_raw(Box::new(GameInputCallbackContext { shared }));
        let register: RegisterReadingCallbackFn =
            unsafe { vtable_method(game_input, GAME_INPUT_REGISTER_READING_CALLBACK_SLOT) };
        let mut token = 0u64;
        let hr = unsafe {
            register(
                game_input,
                null_mut(),
                GAME_INPUT_KIND_RAW_DEVICE_REPORT,
                context.cast(),
                game_input_callback,
                &mut token,
            )
        };
        if hr < 0 || token == 0 {
            unsafe {
                drop(Box::from_raw(context));
                release_object(game_input, GAME_INPUT_RELEASE_SLOT);
                FreeLibrary(module);
            }
            return Err(anyhow!(
                "GameInput 原始报告回调注册失败: HRESULT=0x{:08X}",
                hr as u32
            ));
        }

        info!("GameInput/GIP 原始报告监听已启动");
        Ok(GameInputRuntime {
            module,
            game_input,
            callback_token: token,
            context,
        })
    }

    unsafe fn create_game_input(module: HMODULE, game_input: *mut *mut GameInput) -> i32 {
        if let Some(proc) = unsafe { GetProcAddress(module, GAME_INPUT_INITIALIZE_EXPORT.as_ptr()) }
        {
            let initialize: GameInputInitializeFn = unsafe { transmute(proc) };
            return unsafe { initialize(&IID_GAME_INPUT, game_input.cast::<*mut c_void>()) };
        }

        let Some(proc) = (unsafe { GetProcAddress(module, GAME_INPUT_CREATE_EXPORT.as_ptr()) })
        else {
            return -1;
        };
        let create: GameInputCreateFn = unsafe { transmute(proc) };
        let mut legacy = null_mut();
        let hr = unsafe { create(&mut legacy) };
        if hr < 0 || legacy.is_null() {
            return hr;
        }

        let query: QueryInterfaceFn = unsafe { vtable_method(legacy, 0) };
        let hr = unsafe { query(legacy, &IID_GAME_INPUT, game_input.cast::<*mut c_void>()) };
        unsafe { release_object(legacy, GAME_INPUT_RELEASE_SLOT) };
        hr
    }

    unsafe fn unregister_callback(runtime: GameInputRuntime) {
        let unregister: UnregisterCallbackFn =
            unsafe { vtable_method(runtime.game_input, GAME_INPUT_UNREGISTER_CALLBACK_SLOT) };
        let unregistered = unsafe { unregister(runtime.game_input, runtime.callback_token) };
        if unregistered == 0 {
            // UnregisterCallback 返回 false 时不能释放回调上下文或卸载 DLL，
            // 否则仍在排队的回调会访问悬空指针。先停止回调并保守保留运行库。
            warn!("GameInput 原始报告回调注销未确认完成，保留运行库避免回调悬空");
            let stop: StopCallbackFn =
                unsafe { vtable_method(runtime.game_input, GAME_INPUT_STOP_CALLBACK_SLOT) };
            unsafe { stop(runtime.game_input, runtime.callback_token) };
            return;
        }

        unsafe {
            drop(Box::from_raw(runtime.context));
            release_object(runtime.game_input, GAME_INPUT_RELEASE_SLOT);
            FreeLibrary(runtime.module);
        }
    }

    unsafe extern "system" fn game_input_callback(
        _callback_token: u64,
        context: *mut c_void,
        reading: *mut GameInputReading,
    ) {
        if context.is_null() || reading.is_null() {
            return;
        }
        let context = unsafe { &*(context as *const GameInputCallbackContext) };
        context.shared.process_reading(reading);
    }

    unsafe fn device_identity(
        device: *mut GameInputDevice,
    ) -> Option<(GameInputDeviceKey, GameInputDeviceIdentity)> {
        if device.is_null() {
            return None;
        }
        let mut info = null();
        let get_info: DeviceGetDeviceInfoFn =
            unsafe { vtable_method(device, GAME_INPUT_DEVICE_GET_DEVICE_INFO_SLOT) };
        let hr = unsafe { get_info(device, &mut info) };
        if hr < 0 || info.is_null() {
            return None;
        }
        let info = unsafe { &*info };
        let path = unsafe { utf8_string(info.pnp_path) };
        let display_name = unsafe { utf8_string(info.display_name) };
        let identity = GameInputDeviceIdentity {
            vendor_id: (info.vendor_id != 0).then_some(info.vendor_id),
            product_id: (info.product_id != 0).then_some(info.product_id),
            usage_page: (info.usage.page != 0).then_some(info.usage.page),
            usage: (info.usage.id != 0).then_some(info.usage.id),
            device_path: path.clone(),
            display_name,
        };
        let key = if info.device_id.iter().any(|value| *value != 0) {
            GameInputDeviceKey::Id(info.device_id)
        } else if !path.is_empty() {
            GameInputDeviceKey::Path(path)
        } else {
            GameInputDeviceKey::Pointer(device as usize)
        };
        Some((key, identity))
    }

    unsafe fn utf8_string(value: *const c_char) -> String {
        if value.is_null() {
            return String::new();
        }
        unsafe { CStr::from_ptr(value) }
            .to_string_lossy()
            .into_owned()
    }

    unsafe fn release_object<T>(object: *mut T, slot: usize) {
        if object.is_null() {
            return;
        }
        let release: ReleaseFn = unsafe { vtable_method(object, slot) };
        let _ = unsafe { release(object.cast()) };
    }

    unsafe fn vtable_method<T, F>(object: *mut T, slot: usize) -> F {
        let object = object.cast::<GameInputObject>();
        let vtable = unsafe { (*object).vtable };
        let function = unsafe { *vtable.add(slot) };
        unsafe { transmute_copy(&function) }
    }

    fn load_game_input_module() -> Option<HMODULE> {
        let mut create_fallback = None;
        for name in ["gameinput.dll", "gameinputredist.dll"] {
            let mut wide = name.encode_utf16().collect::<Vec<_>>();
            wide.push(0);
            let module = unsafe { LoadLibraryW(wide.as_ptr()) };
            let has_initialize = !module.is_null()
                && unsafe { GetProcAddress(module, GAME_INPUT_INITIALIZE_EXPORT.as_ptr()) }
                    .is_some();
            let has_create = !module.is_null()
                && unsafe { GetProcAddress(module, GAME_INPUT_CREATE_EXPORT.as_ptr()) }.is_some();
            if has_initialize {
                if let Some(fallback) = create_fallback.take() {
                    unsafe { FreeLibrary(fallback) };
                }
                return Some(module);
            }
            if has_create && create_fallback.is_none() {
                create_fallback = Some(module);
            } else if !module.is_null() {
                unsafe { FreeLibrary(module) };
            }
        }
        create_fallback
    }
}

#[cfg(not(windows))]
mod platform {
    use crate::raw_input::RawInputRate;
    use anyhow::Result;
    use std::time::Duration;

    #[derive(Clone, Default)]
    pub struct GameInputTelemetry;

    impl GameInputTelemetry {
        pub fn snapshot_rates(&self, _elapsed: Duration) -> Vec<RawInputRate> {
            Vec::new()
        }
    }

    #[derive(Default)]
    pub struct GameInputMonitor;

    impl GameInputMonitor {
        pub fn new() -> Self {
            Self
        }

        pub fn telemetry(&self) -> GameInputTelemetry {
            GameInputTelemetry
        }

        pub fn start(&mut self) -> Result<()> {
            Ok(())
        }

        pub fn stop(&mut self) {}
    }
}

pub use platform::GameInputMonitor;
