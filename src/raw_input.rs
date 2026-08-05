//! Windows Raw Input 遥测。
//!
//! 这个模块只统计 HID 报告，不解析报告内容。WGI/XInput 继续负责标准化
//! 输入状态；Raw Input 通过 `WM_INPUT` 接收底层报告，避免把后端读取频率
//! 误当成手柄原始报告率。

#[cfg(windows)]
mod platform {
    use crate::types::DeviceDescriptor;
    use anyhow::{anyhow, Result};
    use log::{debug, info};
    use std::collections::{HashMap, HashSet};
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{GetLastError, HANDLE, HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::{
        GetRawInputBuffer, GetRawInputData, GetRawInputDeviceInfoW, GetRawInputDeviceList,
        RegisterRawInputDevices, RAWHID, RAWINPUT, RAWINPUTDEVICE, RAWINPUTDEVICELIST,
        RAWINPUTHEADER, RIDEV_DEVNOTIFY, RIDEV_INPUTSINK, RIDI_DEVICEINFO, RIDI_DEVICENAME,
        RID_DEVICE_INFO, RID_INPUT, RIM_TYPEHID,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetWindowLongPtrW, KillTimer, PostThreadMessageW, RegisterClassW, SetTimer,
        SetWindowLongPtrW, CREATESTRUCTW, GIDC_ARRIVAL, GIDC_REMOVAL, GWLP_USERDATA, HWND_MESSAGE,
        MSG, WM_INPUT, WM_INPUT_DEVICE_CHANGE, WM_NCCREATE, WM_NCDESTROY, WM_QUIT, WM_TIMER,
        WNDCLASSW,
    };

    const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
    const HID_USAGE_JOYSTICK: u16 = 0x04;
    const HID_USAGE_GAMEPAD: u16 = 0x05;
    const MAX_RAW_INPUT_DEVICES: usize = 4096;
    const RAW_INPUT_REFRESH_TIMER_ID: usize = 1;
    const RAW_INPUT_REFRESH_INTERVAL_MS: u32 = 1_000;
    /// 防止异常的系统缓冲区大小导致 Raw Input 线程无界分配或长时间阻塞。
    const MAX_RAW_INPUT_BUFFER_BYTES: usize = 16 * 1024 * 1024;
    const RAW_INPUT_CLASS: &[u16] = &[
        'G' as u16, 'a' as u16, 'm' as u16, 'e' as u16, 'p' as u16, 'a' as u16, 'd' as u16,
        'T' as u16, 'o' as u16, 'o' as u16, 'l' as u16, 'R' as u16, 'a' as u16, 'w' as u16,
        'I' as u16, 'n' as u16, 'p' as u16, 'u' as u16, 't' as u16, 0,
    ];

    /// 原始报告率的来源。
    ///
    /// WGI/XInput 的状态读取率不属于这里的枚举；它们仍通过
    /// `AnalyzerStats::report_hz` 单独展示。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum RawInputSource {
        /// GameInput/GIP 提供的原始设备报告。
        GameInput,
        /// Windows Raw Input 提供的原始 HID 报告。
        RawInput,
    }

    /// 一个原始设备在一个统计窗口内的报告计数。
    #[allow(dead_code)]
    #[derive(Debug, Clone)]
    pub struct RawInputRate {
        pub source: RawInputSource,
        pub vendor_id: Option<u16>,
        pub product_id: Option<u16>,
        pub usage_page: Option<u16>,
        pub usage: Option<u16>,
        pub report_hz: Option<f64>,
        pub report_count: u64,
        pub message_count: u64,
        pub batched_report_count: u64,
        pub device_path: String,
    }

    impl RawInputRate {
        /// 通过物理 VID/PID 或兼容接口 VID/PID 关联到逻辑手柄。
        ///
        /// 同一个物理手柄可能暴露多个 HID collection，调用方会优先选择
        /// Game Pad usage，避免把同一设备的多个 collection 直接相加。
        pub fn matches_device(&self, descriptor: &DeviceDescriptor) -> bool {
            let expected = [
                descriptor.vendor_id.zip(descriptor.product_id),
                descriptor
                    .interface_vendor_id
                    .zip(descriptor.interface_product_id),
            ];
            let direct = self.vendor_id.zip(self.product_id);
            let path_pairs = parse_vid_pid_pairs(&self.device_path);
            expected.iter().flatten().any(|pair| {
                direct == Some(*pair) || path_pairs.iter().any(|path_pair| path_pair == pair)
            })
        }

        pub fn preferred_gamepad_collection(&self) -> bool {
            self.usage_page == Some(HID_USAGE_PAGE_GENERIC) && self.usage == Some(HID_USAGE_GAMEPAD)
        }
    }

    #[derive(Debug, Clone)]
    struct RawDeviceIdentity {
        vendor_id: Option<u16>,
        product_id: Option<u16>,
        usage_page: Option<u16>,
        usage: Option<u16>,
        device_path: String,
    }

    struct RawInputDiscovery {
        usages: Vec<(u16, u16)>,
        devices: Vec<RawDeviceIdentity>,
        complete: bool,
    }

    struct RawDeviceCounter {
        identity: RawDeviceIdentity,
        report_count: AtomicU64,
        message_count: AtomicU64,
        batched_report_count: AtomicU64,
    }

    impl RawDeviceCounter {
        fn new(identity: RawDeviceIdentity) -> Self {
            Self {
                identity,
                report_count: AtomicU64::new(0),
                message_count: AtomicU64::new(0),
                batched_report_count: AtomicU64::new(0),
            }
        }

        fn take_rate(&self, elapsed: Duration) -> RawInputRate {
            let report_count = self.report_count.swap(0, Ordering::AcqRel);
            let message_count = self.message_count.swap(0, Ordering::AcqRel);
            let batched_report_count = self.batched_report_count.swap(0, Ordering::AcqRel);
            let seconds = elapsed.as_secs_f64();
            RawInputRate {
                source: RawInputSource::RawInput,
                vendor_id: self.identity.vendor_id,
                product_id: self.identity.product_id,
                usage_page: self.identity.usage_page,
                usage: self.identity.usage,
                report_hz: (report_count > 0 && seconds > 0.0)
                    .then_some(report_count as f64 / seconds),
                report_count,
                message_count,
                batched_report_count,
                device_path: self.identity.device_path.clone(),
            }
        }
    }

    struct RawInputShared {
        stop: AtomicBool,
        counters: Mutex<HashMap<usize, Arc<RawDeviceCounter>>>,
    }

    impl RawInputShared {
        fn new() -> Self {
            Self {
                stop: AtomicBool::new(false),
                counters: Mutex::new(HashMap::new()),
            }
        }
    }

    /// 采集线程以外使用的轻量句柄；报告线程只写原子计数，统计线程定期交换计数。
    #[derive(Clone)]
    pub struct RawInputTelemetry {
        shared: Arc<RawInputShared>,
    }

    impl RawInputTelemetry {
        pub fn snapshot_rates(&self, elapsed: Duration) -> Vec<RawInputRate> {
            let Ok(counters) = self.shared.counters.lock() else {
                // 遥测锁异常时只放弃当前窗口，不能影响 WGI/XInput 主输入线程。
                return Vec::new();
            };
            counters
                .values()
                .map(|counter| counter.take_rate(elapsed))
                .collect()
        }
    }

    /// Raw Input 生命周期控制器。
    pub struct RawInputMonitor {
        shared: Arc<RawInputShared>,
        thread: Option<JoinHandle<()>>,
        thread_id: Option<u32>,
    }

    impl RawInputMonitor {
        pub fn new() -> Self {
            Self {
                shared: Arc::new(RawInputShared::new()),
                thread: None,
                thread_id: None,
            }
        }

        pub fn telemetry(&self) -> RawInputTelemetry {
            RawInputTelemetry {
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

            let shared = Arc::clone(&self.shared);
            let (ready_tx, ready_rx) = mpsc::sync_channel(1);
            let handle = thread::Builder::new()
                .name("gamepad-raw-input".into())
                .spawn(move || raw_input_thread(shared, ready_tx))
                .map_err(|error| anyhow!("创建 Raw Input 线程失败: {error}"))?;

            match ready_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(thread_id)) => {
                    self.thread_id = Some(thread_id);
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
                    Err(anyhow!("等待 Raw Input 初始化失败: {error}"))
                }
            }
        }

        pub fn stop(&mut self) {
            self.shared.stop.store(true, Ordering::Release);
            if let Some(thread_id) = self.thread_id.take() {
                unsafe {
                    let _ = PostThreadMessageW(thread_id, WM_QUIT, 0, 0);
                }
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    impl Drop for RawInputMonitor {
        fn drop(&mut self) {
            self.stop();
        }
    }

    struct RawInputWindowState {
        shared: Arc<RawInputShared>,
        counters: HashMap<usize, Arc<RawDeviceCounter>>,
        data_buffer: Vec<u64>,
        buffered_data: Vec<u64>,
        registered_usages: Vec<(u16, u16)>,
        known_device_paths: HashSet<String>,
        missing_device_handle_logged: bool,
    }

    impl RawInputWindowState {
        fn new(shared: Arc<RawInputShared>) -> Self {
            Self {
                shared,
                counters: HashMap::new(),
                data_buffer: vec![0; 512],
                buffered_data: vec![0; 4096],
                registered_usages: Vec::new(),
                known_device_paths: HashSet::new(),
                missing_device_handle_logged: false,
            }
        }

        fn counter_for(&mut self, device: HANDLE) -> Arc<RawDeviceCounter> {
            let key = device as usize;
            if let Some(counter) = self.counters.get(&key) {
                return Arc::clone(counter);
            }
            let identity = query_device_identity(device);
            info!(
                "Raw Input 设备: vid={:?} pid={:?} usage={:?}:{:?} path={}",
                identity.vendor_id,
                identity.product_id,
                identity.usage_page,
                identity.usage,
                identity.device_path
            );
            let counter = Arc::new(RawDeviceCounter::new(identity));
            self.counters.insert(key, Arc::clone(&counter));
            if let Ok(mut counters) = self.shared.counters.lock() {
                counters.insert(key, Arc::clone(&counter));
            }
            counter
        }

        fn remove_device(&mut self, device: HANDLE) {
            let key = device as usize;
            self.counters.remove(&key);
            if let Ok(mut counters) = self.shared.counters.lock() {
                counters.remove(&key);
            }
        }

        fn refresh_registrations(&mut self, hwnd: HWND) -> Result<()> {
            let discovery = discover_hid_devices();
            let current_paths = discovery
                .devices
                .iter()
                .map(|device| normalize_device_path(&device.device_path))
                .collect::<HashSet<_>>();
            let usages_changed = self.registered_usages != discovery.usages;
            let devices_changed = discovery.complete && current_paths != self.known_device_paths;

            if discovery.complete && devices_changed {
                for device in &discovery.devices {
                    let path = normalize_device_path(&device.device_path);
                    if !self.known_device_paths.contains(&path) {
                        info!(
                            "Raw Input 枚举: vid={:?} pid={:?} usage={:04x}:{:04x} path={}",
                            device.vendor_id,
                            device.product_id,
                            device.usage_page.unwrap_or_default(),
                            device.usage.unwrap_or_default(),
                            device.device_path
                        );
                    }
                }
                for removed in self.known_device_paths.difference(&current_paths) {
                    info!("Raw Input 设备移除: path={removed}");
                }
            }

            // 设备路径发生变化时必须重新注册，即使 Usage Page/Usage 没有变化。
            // WGI 设备列表可能晚于 Raw Input 初始扫描才完成。
            if self.registered_usages.is_empty() || usages_changed || devices_changed {
                register_hid_collections(hwnd, &discovery.usages)?;
                self.registered_usages = discovery.usages.clone();
            }
            if discovery.complete {
                self.known_device_paths = current_paths;
            }
            Ok(())
        }
    }

    /// 注册当前系统中所有可能属于手柄的 HID 顶层集合。
    ///
    /// 不能只注册 Generic Desktop/Joystick 和 Gamepad：不少 XInput/WGI
    /// 兼容手柄把输入报告暴露在厂商自定义 Usage Page，WGI 仍能看到它，
    /// 但 Raw Input 不会因为只注册 0x01:0x04/0x05 而收到报告。
    fn register_hid_collections(hwnd: HWND, usages: &[(u16, u16)]) -> Result<()> {
        let registrations = usages
            .iter()
            .map(|&(usage_page, usage)| RAWINPUTDEVICE {
                usUsagePage: usage_page,
                usUsage: usage,
                dwFlags: RIDEV_INPUTSINK | RIDEV_DEVNOTIFY,
                hwndTarget: hwnd,
            })
            .collect::<Vec<_>>();

        let registered = unsafe {
            RegisterRawInputDevices(
                registrations.as_ptr(),
                registrations.len() as u32,
                size_of::<RAWINPUTDEVICE>() as u32,
            )
        };
        if registered == 0 {
            let error = unsafe { GetLastError() };
            return Err(anyhow!("注册 Raw Input 设备失败: {error}"));
        }

        info!(
            "Raw Input 已注册 {} 个 HID collection: {:?}",
            registrations.len(),
            usages
        );
        Ok(())
    }

    /// 枚举当前连接的 HID 顶层集合，并返回 Usage 与设备路径快照。
    ///
    /// 始终保留标准 joystick/gamepad pair，即使设备列表暂时为空或
    /// `GetRawInputDeviceList` 在热插拔瞬间失败；这样初始化仍可成功。
    fn discover_hid_devices() -> RawInputDiscovery {
        let mut usages = std::collections::BTreeSet::from([
            (HID_USAGE_PAGE_GENERIC, HID_USAGE_JOYSTICK),
            (HID_USAGE_PAGE_GENERIC, HID_USAGE_GAMEPAD),
        ]);
        let fallback = || RawInputDiscovery {
            usages: usages.iter().copied().collect(),
            devices: Vec::new(),
            complete: false,
        };
        let list_size = size_of::<RAWINPUTDEVICELIST>() as u32;
        let mut device_count = 0u32;
        let result = unsafe { GetRawInputDeviceList(null_mut(), &mut device_count, list_size) };
        if result == u32::MAX || device_count == 0 {
            info!(
                "枚举 Raw Input HID collection 失败或当前为空，使用标准 pair: result={} count={}",
                result, device_count
            );
            return fallback();
        }

        let requested = (device_count as usize).min(MAX_RAW_INPUT_DEVICES);
        let mut raw_devices = vec![RAWINPUTDEVICELIST::default(); requested];
        let mut capacity = requested as u32;
        let result =
            unsafe { GetRawInputDeviceList(raw_devices.as_mut_ptr(), &mut capacity, list_size) };
        if result == u32::MAX {
            info!("读取 Raw Input HID collection 列表失败: {}", unsafe {
                GetLastError()
            });
            return fallback();
        }

        let mut devices = Vec::new();
        let mut seen_paths = HashSet::new();
        for device in raw_devices
            .into_iter()
            .take((result as usize).min(requested))
        {
            if device.dwType != RIM_TYPEHID || device.hDevice.is_null() {
                continue;
            }
            let identity = query_device_identity(device.hDevice);
            let (Some(usage_page), Some(usage)) = (identity.usage_page, identity.usage) else {
                continue;
            };
            if is_hid_collection_candidate(usage_page, usage) {
                usages.insert((usage_page, usage));
                let path = normalize_device_path(&identity.device_path);
                if seen_paths.insert(path) {
                    devices.push(identity);
                }
            }
        }

        RawInputDiscovery {
            usages: usages.into_iter().collect(),
            devices,
            complete: true,
        }
    }

    fn normalize_device_path(path: &str) -> String {
        path.to_ascii_uppercase()
    }

    fn is_hid_collection_candidate(usage_page: u16, usage: u16) -> bool {
        // 不订阅标准鼠标和键盘 collection，避免把桌面输入流混入遥测；
        // 厂商自定义 page 以及 Generic Desktop 的其它 usage 均保留，
        // 因为兼容手柄可能不会声明 0x04/0x05。
        !(usage_page == HID_USAGE_PAGE_GENERIC && (usage == 0x02 || usage == 0x06))
    }

    fn raw_input_thread(shared: Arc<RawInputShared>, ready_tx: mpsc::SyncSender<Result<u32>>) {
        let thread_id = unsafe { GetCurrentThreadId() };
        let hinstance = unsafe { GetModuleHandleW(null()) };
        let window_class = WNDCLASSW {
            lpfnWndProc: Some(raw_input_wnd_proc),
            hInstance: hinstance,
            lpszClassName: RAW_INPUT_CLASS.as_ptr(),
            ..Default::default()
        };
        unsafe {
            // 类名是进程内唯一的；重复启动时 RegisterClassW 返回 0，但已有类仍可复用。
            let _ = RegisterClassW(&window_class);
        }

        let state = Box::new(RawInputWindowState::new(shared.clone()));
        let state_ptr = Box::into_raw(state);
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                RAW_INPUT_CLASS.as_ptr(),
                RAW_INPUT_CLASS.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                hinstance,
                state_ptr.cast(),
            )
        };
        if hwnd.is_null() {
            unsafe {
                drop(Box::from_raw(state_ptr));
            }
            let error = unsafe { GetLastError() };
            let _ = ready_tx.send(Err(anyhow!("创建 Raw Input 消息窗口失败: {error}")));
            return;
        }

        let registration_result = unsafe { (&mut *state_ptr).refresh_registrations(hwnd) };
        if let Err(error) = registration_result {
            unsafe {
                DestroyWindow(hwnd);
            }
            let _ = ready_tx.send(Err(error));
            return;
        }
        unsafe {
            // 设备可能在进程启动后才出现，定时重新枚举可以覆盖没有
            // 触发已注册 usage 的 WM_INPUT_DEVICE_CHANGE 情形。
            let _ = SetTimer(
                hwnd,
                RAW_INPUT_REFRESH_TIMER_ID,
                RAW_INPUT_REFRESH_INTERVAL_MS,
                None,
            );
        }

        let _ = ready_tx.send(Ok(thread_id));
        let mut message = MSG::default();
        loop {
            if shared.stop.load(Ordering::Acquire) {
                break;
            }
            let result = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
            if result <= 0 || message.message == WM_QUIT {
                break;
            }
            unsafe {
                DispatchMessageW(&message);
            }
        }
        unsafe {
            let _ = KillTimer(hwnd, RAW_INPUT_REFRESH_TIMER_ID);
            if !hwnd.is_null() {
                DestroyWindow(hwnd);
            }
        }
    }

    unsafe extern "system" fn raw_input_wnd_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match message {
            WM_NCCREATE => {
                let create = &*(lparam as *const CREATESTRUCTW);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
                1
            }
            WM_INPUT => {
                if let Some(state) = window_state(hwnd) {
                    state.read_message(lparam as *mut c_void);
                }
                // 让 DefWindowProc 完成 WM_INPUT 原始句柄的系统清理。
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            WM_INPUT_DEVICE_CHANGE => {
                if wparam == GIDC_ARRIVAL as usize {
                    // 新设备可能使用不同的 HID top-level collection。重新枚举并注册
                    // 当前所有 collection，避免只监听 Generic Gamepad/Joystick 导致
                    // 某些授权手柄没有任何 Raw Input 报告。
                    if let Some(state) = window_state(hwnd) {
                        if let Err(error) = state.refresh_registrations(hwnd) {
                            debug!("Raw Input 热插拔后刷新设备注册失败: {error}");
                        }
                    }
                } else if wparam == GIDC_REMOVAL as usize {
                    if let Some(state) = window_state(hwnd) {
                        state.remove_device(lparam as HANDLE);
                    }
                }
                0
            }
            WM_TIMER if wparam == RAW_INPUT_REFRESH_TIMER_ID => {
                if let Some(state) = window_state(hwnd) {
                    if let Err(error) = state.refresh_registrations(hwnd) {
                        debug!("Raw Input 定时刷新设备注册失败: {error}");
                    }
                }
                0
            }
            WM_NCDESTROY => {
                let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
                if state_ptr != 0 {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(state_ptr as *mut RawInputWindowState));
                }
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }

    unsafe fn window_state<'a>(hwnd: HWND) -> Option<&'a mut RawInputWindowState> {
        let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
        (state_ptr != 0).then(|| &mut *(state_ptr as *mut RawInputWindowState))
    }

    impl RawInputWindowState {
        fn read_message(&mut self, raw_handle: *mut c_void) {
            let raw_handle = raw_handle as windows_sys::Win32::UI::Input::HRAWINPUT;
            let mut required = 0u32;
            let header_size = size_of::<RAWINPUTHEADER>() as u32;
            let result = unsafe {
                GetRawInputData(
                    raw_handle,
                    RID_INPUT,
                    null_mut(),
                    &mut required,
                    header_size,
                )
            };
            if result == u32::MAX || required == 0 {
                return;
            }
            if required as usize > MAX_RAW_INPUT_BUFFER_BYTES {
                debug!(
                    "Raw Input 单条报告需求过大 ({} bytes)，跳过当前报告",
                    required
                );
                return;
            }
            resize_u64_buffer(&mut self.data_buffer, required as usize);
            let mut capacity = (self.data_buffer.len() * size_of::<u64>()) as u32;
            let read = unsafe {
                GetRawInputData(
                    raw_handle,
                    RID_INPUT,
                    self.data_buffer.as_mut_ptr().cast::<c_void>(),
                    &mut capacity,
                    header_size,
                )
            };
            if read != u32::MAX {
                unsafe {
                    self.process_raw(self.data_buffer.as_ptr() as *const RAWINPUT, read as usize);
                }
            }

            // GetMessage 已经移除了当前 WM_INPUT；此处继续清理同一线程队列中积压的报告。
            self.drain_buffered();
        }

        fn drain_buffered(&mut self) {
            let header_size = size_of::<RAWINPUTHEADER>() as u32;
            loop {
                let mut buffer_size = (self.buffered_data.len() * size_of::<u64>()) as u32;
                let count = unsafe {
                    GetRawInputBuffer(
                        self.buffered_data.as_mut_ptr() as *mut RAWINPUT,
                        &mut buffer_size,
                        header_size,
                    )
                };
                if count == 0 {
                    break;
                }
                if count == u32::MAX {
                    if buffer_size == 0 {
                        break;
                    }
                    if buffer_size as usize > MAX_RAW_INPUT_BUFFER_BYTES {
                        debug!(
                            "Raw Input 缓冲区需求过大 ({} bytes)，跳过本批次",
                            buffer_size
                        );
                        return;
                    }
                    resize_u64_buffer(&mut self.buffered_data, buffer_size as usize);
                    continue;
                }

                let buffer_capacity = self.buffered_data.len() * size_of::<u64>();
                let mut offset = 0usize;
                for _ in 0..count {
                    let Some(header_end) = offset.checked_add(header_size as usize) else {
                        debug!("Raw Input 缓冲区偏移溢出，丢弃当前批次");
                        return;
                    };
                    if header_end > buffer_capacity {
                        debug!("Raw Input 缓冲区头部越界，丢弃当前批次");
                        return;
                    }

                    let raw = unsafe {
                        self.buffered_data.as_ptr().cast::<u8>().add(offset) as *const RAWINPUT
                    };
                    let block_size = unsafe { (*raw).header.dwSize as usize };
                    if block_size < header_size as usize {
                        debug!("Raw Input 记录长度异常，丢弃当前批次");
                        return;
                    }
                    let Some(block_end) = offset.checked_add(block_size) else {
                        debug!("Raw Input 记录长度溢出，丢弃当前批次");
                        return;
                    };
                    if block_end > buffer_capacity {
                        debug!("Raw Input 记录越过缓冲区，丢弃当前批次");
                        return;
                    }

                    unsafe {
                        self.process_raw(raw, block_size);
                    }

                    let Some(next_offset) = align_raw_input_offset(block_end) else {
                        debug!("Raw Input 下一条记录偏移溢出，丢弃当前批次");
                        return;
                    };
                    if next_offset <= offset || next_offset > buffer_capacity {
                        debug!("Raw Input 下一条记录偏移异常，丢弃当前批次");
                        return;
                    }
                    offset = next_offset;
                }
            }
        }

        unsafe fn process_raw(&mut self, raw: *const RAWINPUT, raw_size: usize) {
            let hid_header_size = size_of::<u32>() * 2;
            let minimum_size = size_of::<RAWINPUTHEADER>() + hid_header_size;
            if raw.is_null() || (raw as usize) % RAW_INPUT_ALIGNMENT != 0 || raw_size < minimum_size
            {
                return;
            }

            let header = (*raw).header;
            if header.dwType != RIM_TYPEHID {
                return;
            }

            let hid: RAWHID = (*raw).data.hid;
            if hid.dwCount == 0 || hid.dwSizeHid == 0 {
                return;
            }
            let Some(payload_size) = (hid.dwSizeHid as usize).checked_mul(hid.dwCount as usize)
            else {
                return;
            };
            let Some(required_size) = minimum_size.checked_add(payload_size) else {
                return;
            };
            if required_size > raw_size {
                return;
            }

            let device = (*raw).header.hDevice;
            if device.is_null() {
                // 没有 hDevice 就无法把报告可靠地归属到具体手柄；不能把
                // 多个无句柄报告放进同一个 HashMap key，避免伪造回报率。
                if !self.missing_device_handle_logged {
                    info!("Raw Input HID 报告缺少设备句柄，跳过当前报告");
                    self.missing_device_handle_logged = true;
                }
                return;
            }
            let counter = self.counter_for(device);
            counter.message_count.fetch_add(1, Ordering::Relaxed);
            counter
                .report_count
                .fetch_add(u64::from(hid.dwCount), Ordering::Relaxed);
            if hid.dwCount > 1 {
                counter
                    .batched_report_count
                    .fetch_add(u64::from(hid.dwCount), Ordering::Relaxed);
            }
        }
    }

    fn resize_u64_buffer(buffer: &mut Vec<u64>, bytes: usize) {
        let words = bytes.saturating_add(size_of::<u64>() - 1) / size_of::<u64>();
        if buffer.len() < words {
            buffer.resize(words.max(buffer.len().saturating_mul(2)), 0);
        }
    }

    /// `GetRawInputBuffer` 返回的是变长 `RAWINPUT` 数组。
    ///
    /// Windows 的 `NEXTRAWINPUTBLOCK` 在 x64/WOW64 上会把下一条记录向上
    /// 对齐到 8 字节；不能直接使用 `offset += dwSize`，否则第二条记录
    /// 可能落在未对齐地址并触发 Rust 的指针对齐检查。
    const RAW_INPUT_ALIGNMENT: usize = size_of::<u64>();

    fn align_raw_input_offset(offset: usize) -> Option<usize> {
        let mask = RAW_INPUT_ALIGNMENT - 1;
        offset.checked_add(mask).map(|value| value & !mask)
    }

    fn query_device_identity(device: HANDLE) -> RawDeviceIdentity {
        let device_path = query_device_name(device);
        let (mut vendor_id, mut product_id) = parse_vid_pid(&device_path);
        let mut usage_page = None;
        let mut usage = None;

        let mut info = RID_DEVICE_INFO {
            cbSize: size_of::<RID_DEVICE_INFO>() as u32,
            ..Default::default()
        };
        let mut info_size = size_of::<RID_DEVICE_INFO>() as u32;
        let result = unsafe {
            GetRawInputDeviceInfoW(
                device,
                RIDI_DEVICEINFO,
                (&mut info as *mut RID_DEVICE_INFO).cast::<c_void>(),
                &mut info_size,
            )
        };
        if result != u32::MAX && info.dwType == RIM_TYPEHID {
            let hid = unsafe { info.Anonymous.hid };
            usage_page = Some(hid.usUsagePage);
            usage = Some(hid.usUsage);
            if vendor_id.is_none() {
                vendor_id = u16::try_from(hid.dwVendorId).ok();
            }
            if product_id.is_none() {
                product_id = u16::try_from(hid.dwProductId).ok();
            }
        }

        RawDeviceIdentity {
            vendor_id,
            product_id,
            usage_page,
            usage,
            device_path,
        }
    }

    fn query_device_name(device: HANDLE) -> String {
        let mut chars = 0u32;
        let result =
            unsafe { GetRawInputDeviceInfoW(device, RIDI_DEVICENAME, null_mut(), &mut chars) };
        if result == u32::MAX || chars == 0 {
            return String::new();
        }
        let mut buffer = vec![0u16; chars as usize + 1];
        let mut capacity = buffer.len() as u32;
        let result = unsafe {
            GetRawInputDeviceInfoW(
                device,
                RIDI_DEVICENAME,
                buffer.as_mut_ptr().cast::<c_void>(),
                &mut capacity,
            )
        };
        if result == u32::MAX {
            return String::new();
        }
        String::from_utf16_lossy(&buffer[..(result as usize).min(buffer.len())])
    }

    fn parse_vid_pid(path: &str) -> (Option<u16>, Option<u16>) {
        let upper = path.to_ascii_uppercase();
        (parse_hex_tag(&upper, "VID_"), parse_hex_tag(&upper, "PID_"))
    }

    /// 设备接口路径偶尔同时包含兼容接口和物理设备的 VID/PID。保留所有
    /// 成对标记，避免只取第一个 pair 导致物理设备关联失败。
    fn parse_vid_pid_pairs(path: &str) -> Vec<(u16, u16)> {
        let upper = path.to_ascii_uppercase();
        let mut pairs = Vec::new();
        let mut cursor = 0usize;
        while let Some(relative_vid) = upper[cursor..].find("VID_") {
            let vid_start = cursor + relative_vid + 4;
            let Some(vendor) = parse_hex_at(&upper, vid_start) else {
                cursor = vid_start;
                continue;
            };
            let Some(relative_pid) = upper[vid_start..].find("PID_") else {
                break;
            };
            let pid_marker = vid_start + relative_pid;
            // 下一个 VID_ 出现在当前 PID_ 之前时，当前片段不是一个完整 pair，
            // 从新的 VID_ 重新尝试。
            if upper[vid_start..pid_marker].contains("VID_") {
                cursor = vid_start;
                continue;
            }
            let pid_start = pid_marker + 4;
            let Some(product) = parse_hex_at(&upper, pid_start) else {
                cursor = pid_start;
                continue;
            };
            pairs.push((vendor, product));
            cursor = pid_start + 4;
        }
        pairs.sort_unstable();
        pairs.dedup();
        pairs
    }

    fn parse_hex_at(value: &str, start: usize) -> Option<u16> {
        let text = value.get(start..start.saturating_add(4))?;
        u16::from_str_radix(text, 16).ok()
    }

    fn parse_hex_tag(value: &str, tag: &str) -> Option<u16> {
        let start = value.find(tag)? + tag.len();
        let end = start.saturating_add(4);
        let text = value.get(start..end)?;
        u16::from_str_radix(text, 16).ok()
    }

    pub fn raw_rate_for_device(
        descriptor: &DeviceDescriptor,
        rates: &[RawInputRate],
    ) -> Option<f64> {
        let mut matches: Vec<&RawInputRate> = rates
            .iter()
            .filter(|rate| rate.matches_device(descriptor))
            .collect();
        if matches.is_empty() {
            return None;
        }
        // GameInput/GIP 是首选的原始报告源；Raw Input 仅作为第二层补充。
        // 两者都命中同一设备时，不把同一报告流相加，也不让 HID collection
        // 的计数覆盖 GameInput 的原始报告计数。
        let game_input: Vec<&RawInputRate> = matches
            .iter()
            .copied()
            .filter(|rate| rate.source == RawInputSource::GameInput && rate.report_hz.is_some())
            .collect();
        if !game_input.is_empty() {
            matches = game_input;
        }
        let preferred: Vec<&RawInputRate> = matches
            .iter()
            .copied()
            .filter(|rate| rate.preferred_gamepad_collection())
            .collect();
        if !preferred.is_empty() {
            matches = preferred;
        }
        // 同一物理手柄可能暴露多个 collection，取报告率最高的 collection，
        // 避免重复相加；若存在多个相同 VID/PID 手柄，后续可再用 PnP Path 精确关联。
        matches
            .into_iter()
            .filter_map(|rate| rate.report_hz)
            .max_by(f64::total_cmp)
    }

    /// 单逻辑设备时的保守回退关联。
    ///
    /// XInput 的标准 API 不提供 VID/PID，部分 WGI 驱动也只暴露兼容接口或
    /// 物理父设备其中一侧的身份。只有在当前恰好存在一个可用的 Gamepad
    /// collection（或一个可用的 Joystick collection）时才回退，避免多设备
    /// 场景下把报告率错误分配给其他手柄。
    pub fn raw_rate_for_single_device(rates: &[RawInputRate]) -> Option<f64> {
        let source_rates: Vec<&RawInputRate> = {
            let game_input: Vec<&RawInputRate> = rates
                .iter()
                .filter(|rate| rate.source == RawInputSource::GameInput && rate.report_hz.is_some())
                .collect();
            if game_input.is_empty() {
                rates
                    .iter()
                    .filter(|rate| rate.report_hz.is_some())
                    .collect()
            } else {
                game_input
            }
        };

        let preferred: Vec<&RawInputRate> = source_rates
            .iter()
            .copied()
            .filter(|rate| rate.preferred_gamepad_collection())
            .collect();
        if preferred.len() == 1 {
            let preferred_identity = (preferred[0].vendor_id, preferred[0].product_id);
            let all_same_device = rates
                .iter()
                .filter(|rate| rate.report_hz.is_some())
                .all(|rate| (rate.vendor_id, rate.product_id) == preferred_identity);
            if all_same_device {
                return preferred[0].report_hz;
            }
        }

        let candidates = source_rates;
        (candidates.len() == 1)
            .then(|| candidates[0].report_hz)
            .flatten()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parses_vid_pid_from_raw_input_path() {
            assert_eq!(
                parse_vid_pid(r"\\?\HID#VID_3537&PID_1004&MI_00#abc"),
                (Some(0x3537), Some(0x1004))
            );
        }

        #[test]
        fn matches_physical_pair_when_path_contains_interface_and_physical_ids() {
            let rate = RawInputRate {
                source: RawInputSource::RawInput,
                vendor_id: Some(0x045e),
                product_id: Some(0x02ff),
                usage_page: Some(HID_USAGE_PAGE_GENERIC),
                usage: Some(HID_USAGE_GAMEPAD),
                report_hz: Some(1_000.0),
                report_count: 1_000,
                message_count: 1_000,
                batched_report_count: 0,
                device_path: String::from(
                    r"\\?\HID#VID_045E&PID_02FF#VID_3537&PID_1003#collection",
                ),
            };
            let descriptor = DeviceDescriptor {
                id: 1,
                name: String::from("test"),
                vendor_id: Some(0x3537),
                product_id: Some(0x1003),
                interface_vendor_id: None,
                interface_product_id: None,
                guid: String::new(),
                is_standard: true,
                power: Default::default(),
            };
            assert!(rate.matches_device(&descriptor));
        }

        #[test]
        fn reports_rate_uses_report_count_not_message_count() {
            let counter = RawDeviceCounter::new(RawDeviceIdentity {
                vendor_id: Some(1),
                product_id: Some(2),
                usage_page: Some(HID_USAGE_PAGE_GENERIC),
                usage: Some(HID_USAGE_GAMEPAD),
                device_path: String::new(),
            });
            counter.report_count.store(2_000, Ordering::Relaxed);
            counter.message_count.store(1_000, Ordering::Relaxed);
            let rate = counter.take_rate(Duration::from_secs(1));
            assert_eq!(rate.report_count, 2_000);
            assert_eq!(rate.message_count, 1_000);
            assert_eq!(rate.report_hz, Some(2_000.0));
        }

        #[test]
        fn raw_input_offsets_align_to_eight_bytes() {
            assert_eq!(align_raw_input_offset(0), Some(0));
            assert_eq!(align_raw_input_offset(1), Some(8));
            assert_eq!(align_raw_input_offset(0x27), Some(0x28));
            assert_eq!(align_raw_input_offset(usize::MAX), None);
        }

        #[test]
        fn single_device_fallback_prefers_gamepad_collection() {
            let rates = vec![
                RawInputRate {
                    source: RawInputSource::RawInput,
                    vendor_id: Some(1),
                    product_id: Some(2),
                    usage_page: Some(HID_USAGE_PAGE_GENERIC),
                    usage: Some(HID_USAGE_JOYSTICK),
                    report_hz: Some(2_000.0),
                    report_count: 2_000,
                    message_count: 2_000,
                    batched_report_count: 0,
                    device_path: String::new(),
                },
                RawInputRate {
                    source: RawInputSource::RawInput,
                    vendor_id: Some(1),
                    product_id: Some(2),
                    usage_page: Some(HID_USAGE_PAGE_GENERIC),
                    usage: Some(HID_USAGE_GAMEPAD),
                    report_hz: Some(1_000.0),
                    report_count: 1_000,
                    message_count: 1_000,
                    batched_report_count: 0,
                    device_path: String::new(),
                },
            ];
            assert_eq!(raw_rate_for_single_device(&rates), Some(1_000.0));
        }

        #[test]
        fn single_device_fallback_rejects_different_raw_device() {
            let rates = vec![
                RawInputRate {
                    source: RawInputSource::RawInput,
                    vendor_id: Some(1),
                    product_id: Some(2),
                    usage_page: Some(HID_USAGE_PAGE_GENERIC),
                    usage: Some(HID_USAGE_GAMEPAD),
                    report_hz: Some(1_000.0),
                    report_count: 1_000,
                    message_count: 1_000,
                    batched_report_count: 0,
                    device_path: String::new(),
                },
                RawInputRate {
                    source: RawInputSource::RawInput,
                    vendor_id: Some(3),
                    product_id: Some(4),
                    usage_page: Some(HID_USAGE_PAGE_GENERIC),
                    usage: Some(HID_USAGE_JOYSTICK),
                    report_hz: Some(500.0),
                    report_count: 500,
                    message_count: 500,
                    batched_report_count: 0,
                    device_path: String::new(),
                },
            ];
            assert_eq!(raw_rate_for_single_device(&rates), None);
        }

        #[test]
        fn game_input_source_wins_over_duplicate_raw_input_collection() {
            let descriptor = DeviceDescriptor {
                id: 7,
                name: String::from("test"),
                vendor_id: Some(0x3537),
                product_id: Some(0x1003),
                interface_vendor_id: None,
                interface_product_id: None,
                guid: String::new(),
                is_standard: true,
                power: Default::default(),
            };
            let make_rate = |source, hz| RawInputRate {
                source,
                vendor_id: Some(0x3537),
                product_id: Some(0x1003),
                usage_page: Some(HID_USAGE_PAGE_GENERIC),
                usage: Some(HID_USAGE_GAMEPAD),
                report_hz: Some(hz),
                report_count: hz as u64,
                message_count: hz as u64,
                batched_report_count: 0,
                device_path: String::new(),
            };
            let rates = vec![
                make_rate(RawInputSource::RawInput, 1_000.0),
                make_rate(RawInputSource::GameInput, 2_000.0),
            ];

            assert_eq!(raw_rate_for_device(&descriptor, &rates), Some(2_000.0));
            assert_eq!(raw_rate_for_single_device(&rates), Some(2_000.0));
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use crate::types::DeviceDescriptor;
    use anyhow::Result;
    use std::time::Duration;

    #[allow(dead_code)]
    #[derive(Debug, Clone, Default)]
    pub struct RawInputRate {
        pub source: RawInputSource,
        pub vendor_id: Option<u16>,
        pub product_id: Option<u16>,
        pub usage_page: Option<u16>,
        pub usage: Option<u16>,
        pub report_hz: Option<f64>,
        pub report_count: u64,
        pub message_count: u64,
        pub batched_report_count: u64,
        pub device_path: String,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub enum RawInputSource {
        #[default]
        RawInput,
        GameInput,
    }

    impl RawInputRate {
        pub fn matches_device(&self, _descriptor: &DeviceDescriptor) -> bool {
            false
        }

        pub fn preferred_gamepad_collection(&self) -> bool {
            false
        }
    }

    #[derive(Clone, Default)]
    pub struct RawInputTelemetry;

    impl RawInputTelemetry {
        pub fn snapshot_rates(&self, _elapsed: Duration) -> Vec<RawInputRate> {
            Vec::new()
        }
    }

    #[derive(Default)]
    pub struct RawInputMonitor;

    impl RawInputMonitor {
        pub fn new() -> Self {
            Self
        }

        pub fn telemetry(&self) -> RawInputTelemetry {
            RawInputTelemetry
        }

        pub fn start(&mut self) -> Result<()> {
            Ok(())
        }

        pub fn stop(&mut self) {}
    }

    pub fn raw_rate_for_device(
        _descriptor: &DeviceDescriptor,
        _rates: &[RawInputRate],
    ) -> Option<f64> {
        None
    }

    pub fn raw_rate_for_single_device(_rates: &[RawInputRate]) -> Option<f64> {
        None
    }
}

pub use platform::{
    raw_rate_for_device, raw_rate_for_single_device, RawInputMonitor, RawInputRate, RawInputSource,
};
