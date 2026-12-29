#[cfg(desktop)]
mod supervisor;

#[cfg(desktop)]
use crate::supervisor::{
    normalize_path, pid_matches, spawn_process, CommandPlan, ImageMatcher, ProcessPlan,
    ProcessSupervisor,
};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::{Read, Write},
    net::TcpStream,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
#[cfg(desktop)]
use std::{
    net::{Ipv4Addr, TcpListener},
    process::Command,
    thread,
    time::Instant,
};
#[cfg(desktop)]
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Emitter,
};
use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindowBuilder};

#[cfg(desktop)]
const INSTANCE_FORWARD_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(desktop)]
const SERVICE_STATUS_EVENT: &str = "service-status";

#[cfg(desktop)]
struct SingleInstance {
    guard: InstanceGuard,
    listener: TcpListener,
}

#[cfg(desktop)]
struct InstanceGuard {
    native_mutex: isize,
    port_file: PathBuf,
}

#[cfg(desktop)]
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        close_native_mutex(self.native_mutex);
        let _ = fs::remove_file(&self.port_file);
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ServiceStatus {
    phase: String,
    pid: Option<u32>,
    message: String,
    auto_restart: bool,
    restart_attempts: u32,
    service_path: String,
    working_dir: String,
    env_file: String,
    log_file: String,
    pid_file: String,
    control_state_file: String,
}

#[cfg(desktop)]
#[derive(Clone)]
struct ServiceManager {
    supervisor: Arc<ProcessSupervisor>,
    service_path: PathBuf,
    working_dir: PathBuf,
    env_file: PathBuf,
    control_state_file: PathBuf,
    control_token_file: PathBuf,
}

#[cfg(target_os = "android")]
#[derive(Clone)]
struct ServiceManager {
    working_dir: PathBuf,
    env_file: PathBuf,
    log_file: PathBuf,
    control_state_file: PathBuf,
    control_token_file: PathBuf,
}

#[cfg(target_os = "android")]
impl ServiceManager {
    fn for_embedded(data_dir: &Path, logs_dir: &Path) -> Self {
        Self {
            working_dir: data_dir.to_path_buf(),
            env_file: data_dir.join(".env"),
            log_file: logs_dir.join("zhiwei-service.log"),
            control_state_file: logs_dir.join("control.json"),
            control_token_file: logs_dir.join("control.token"),
        }
    }

    fn log_file_path(&self) -> PathBuf {
        self.log_file.clone()
    }

    fn snapshot(&self) -> ServiceStatus {
        let running = control_health_pid(&self.control_state_file, &self.control_token_file);
        ServiceStatus {
            phase: if running.is_some() {
                "running".to_string()
            } else {
                "starting".to_string()
            },
            pid: running.or_else(|| Some(std::process::id())),
            message: if running.is_some() {
                "内嵌服务运行中".to_string()
            } else {
                "内嵌服务启动中".to_string()
            },
            auto_restart: false,
            restart_attempts: 0,
            service_path: "embedded".to_string(),
            working_dir: self.working_dir.display().to_string(),
            env_file: self.env_file.display().to_string(),
            log_file: self.log_file.display().to_string(),
            pid_file: String::new(),
            control_state_file: self.control_state_file.display().to_string(),
        }
    }

    fn start(&self) -> Result<ServiceStatus, String> {
        Ok(self.snapshot())
    }

    fn stop(&self) -> Result<ServiceStatus, String> {
        Err("Android 内嵌服务随应用启停，暂不支持单独停止".to_string())
    }

    fn restart(&self) -> Result<ServiceStatus, String> {
        Err("Android 内嵌服务随应用启停，暂不支持单独重启".to_string())
    }
}

#[cfg(desktop)]
impl ServiceManager {
    fn discover() -> Result<Self, String> {
        let executable =
            env::current_exe().map_err(|error| format!("无法确定桌面程序路径：{error}"))?;
        let executable_dir = executable
            .parent()
            .ok_or_else(|| "桌面程序路径没有父目录".to_string())?;
        let service_path = resolve_service(executable_dir);
        let working_dir = env::var_os("ZHIWEI_HOME")
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
            .map(|path| absolutize(&path))
            .unwrap_or_else(|| {
                infer_backend_dir(&service_path).unwrap_or_else(|| executable_dir.to_path_buf())
            });
        let logs_dir = working_dir.join("logs");

        fs::create_dir_all(&logs_dir)
            .map_err(|error| format!("无法创建日志目录 {}：{error}", logs_dir.display()))?;

        let log_file = logs_dir.join("zhiwei-service.log");
        let pid_file = logs_dir.join("zhiwei-service.pid");
        let plan = ProcessPlan {
            name: "通道守护",
            program_label: "zhiwei-service.exe",
            log_header: "--- zhiwei-app starting zhiwei-service ---",
            log_file: log_file.clone(),
            pid_file,
            working_dir: working_dir.clone(),
            command: CommandPlan::Exe(service_path.clone()),
            image_matcher: ImageMatcher::Path(service_path.clone()),
            // 显式转发日志级别：中间层（npm / tauri / cargo）可能重整环境，
            // 子进程拿不到 RUST_LOG 就只剩 WARN，服务启动过程将完全不可见。
            env: vec![(
                "RUST_LOG".to_string(),
                env::var("RUST_LOG").unwrap_or_else(|_| "info".to_string()),
            )],
            terminate_tree: false,
            spawn_error_hint:
                "。如果系统提示 Application Control，请在 Windows 安全策略中信任该程序。",
        };
        let supervisor = Arc::new(ProcessSupervisor::new(
            plan,
            Box::new(spawn_process),
            true,
            "stopped",
            "服务尚未启动".to_string(),
        ));
        if !supervisor.refresh_external() {
            if !supervisor.program_exists() {
                supervisor.mark_error(&format!(
                    "未找到 zhiwei-service.exe：{}",
                    service_path.display()
                ));
            } else {
                supervisor.reset_stopped("服务尚未启动");
            }
        }
        Ok(Self {
            supervisor,
            service_path,
            working_dir: working_dir.clone(),
            env_file: resolve_env_file(&working_dir),
            control_state_file: logs_dir.join("control.json"),
            control_token_file: logs_dir.join("control.token"),
        })
    }

    fn log_file_path(&self) -> PathBuf {
        self.supervisor.plan().log_file.clone()
    }

    fn snapshot(&self) -> ServiceStatus {
        let mut status = self.supervisor.snapshot();
        if status.phase != "running" {
            if let Some(pid) = self.external_pid() {
                status.phase = "running".to_string();
                status.pid = Some(pid);
                status.message = "服务已在运行（外部启动）".to_string();
                status.auto_restart = false;
            }
        }
        ServiceStatus {
            phase: status.phase,
            pid: status.pid,
            message: status.message,
            auto_restart: status.auto_restart,
            restart_attempts: status.restart_attempts,
            service_path: self.service_path.display().to_string(),
            working_dir: self.working_dir.display().to_string(),
            env_file: self.env_file.display().to_string(),
            log_file: self.supervisor.plan().log_file.display().to_string(),
            pid_file: self.supervisor.plan().pid_file.display().to_string(),
            control_state_file: self.control_state_file.display().to_string(),
        }
    }

    fn start(&self) -> Result<ServiceStatus, String> {
        if self.external_pid().is_some() {
            return Ok(self.snapshot());
        }
        self.supervisor.start()?;
        Ok(self.snapshot())
    }

    fn stop(&self) -> Result<ServiceStatus, String> {
        if self.external_pid().is_some() {
            return Err("服务由外部启动，桌面壳不管理它；请在启动它的终端里停止".to_string());
        }
        self.supervisor.stop()?;
        Ok(self.snapshot())
    }

    fn restart(&self) -> Result<ServiceStatus, String> {
        if self.external_pid().is_some() {
            return Err("服务由外部启动，桌面壳不管理它；请在启动它的终端里重启".to_string());
        }
        self.supervisor.restart()?;
        Ok(self.snapshot())
    }

    fn tick(&self) -> ServiceStatus {
        self.supervisor.tick();
        self.snapshot()
    }

    /// 识别外部启动的 service：运行中的服务会把 pid 写进 control.json，
    /// 校验进程镜像后即认为同一份服务，避免桌面壳再拉起第二份。
    fn external_pid(&self) -> Option<u32> {
        // supervisor 已经托管（自行启动或按 pid 文件接管）时不做外部识别，
        // 否则 stop / restart 会被误判成“外部进程”而拒绝执行。
        if self.supervisor.snapshot().phase == "running" {
            return None;
        }
        let text = fs::read_to_string(&self.control_state_file).ok()?;
        let value: serde_json::Value = serde_json::from_str(&text).ok()?;
        let pid = u32::try_from(value.get("pid")?.as_u64()?).ok()?;
        if service_image_paths(&self.service_path)
            .iter()
            .any(|path| pid_matches(&ImageMatcher::Path(path.clone()), pid))
        {
            return Some(pid);
        }
        // 进程镜像查询可能被 Windows 权限挡住（尤其是开发态跨终端启动），
        // 再用服务自己的控制接口确认一次 pid，避免把活着的服务显示成已停止。
        control_health_pid(&self.control_state_file, &self.control_token_file)
            .filter(|health_pid| *health_pid == pid)
            .map(|_| pid)
    }
}

fn resolve_service(executable_dir: &Path) -> PathBuf {
    if let Some(configured) = env::var_os("ZHIWEI_SERVICE") {
        if !configured.is_empty() {
            return absolutize(Path::new(&configured));
        }
    }

    let adjacent = executable_dir.join("zhiwei-service.exe");
    if adjacent.is_file() {
        return adjacent;
    }

    if let Some(candidate) = find_service_in_profiles(executable_dir, &preferred_service_profiles())
    {
        return candidate;
    }

    adjacent
}

/// 桌面壳自己是什么构建，就优先用同构建的 service。
///
/// 仓库里同时存在 `backend/target/debug` 与 `backend/target/release` 时，
/// 固定先找 release 会让开发态把手动启动的 debug 服务判定成“已停止”。
fn preferred_service_profiles() -> [&'static str; 2] {
    if cfg!(debug_assertions) {
        ["debug", "release"]
    } else {
        ["release", "debug"]
    }
}

fn find_service_in_profiles(executable_dir: &Path, profiles: &[&str]) -> Option<PathBuf> {
    for ancestor in executable_dir.ancestors() {
        for profile in profiles {
            let candidate = ancestor
                .join("backend")
                .join("target")
                .join(profile)
                .join("zhiwei-service.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// 外部启动的服务可能来自同仓库的另一构建档（debug / release），
/// 识别存活时两个都认，避免状态显示和实际进程不一致。
fn service_image_paths(service_path: &Path) -> Vec<PathBuf> {
    let mut paths = vec![service_path.to_path_buf()];
    let Some(profile_dir) = service_path.parent() else {
        return paths;
    };
    let Some(file_name) = service_path.file_name() else {
        return paths;
    };
    let is_profile_dir = matches!(
        profile_dir.file_name().and_then(|name| name.to_str()),
        Some("debug" | "release")
    );
    let Some(target_dir) = profile_dir.parent().filter(|_| is_profile_dir) else {
        return paths;
    };
    for profile in ["debug", "release"] {
        let candidate = target_dir.join(profile).join(file_name);
        if candidate.is_file() {
            paths.push(candidate);
        }
    }
    paths
}

/// 当前进程的环境档位：`ZHIWEI_ENV` 优先，否则按构建档位推断（debug=dev / release=prod）。
fn env_profile() -> String {
    env::var("ZHIWEI_ENV")
        .ok()
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            if cfg!(debug_assertions) {
                "dev".to_string()
            } else {
                "prod".to_string()
            }
        })
}

/// 在工作目录里找 `.env.<档位>`，找不到再回退旧约定 `.env`。
fn resolve_env_file(working_dir: &Path) -> PathBuf {
    let profile_file = working_dir.join(format!(".env.{}", env_profile()));
    if profile_file.is_file() {
        return profile_file;
    }
    let legacy = working_dir.join(".env");
    if legacy.is_file() {
        return legacy;
    }
    profile_file
}

fn infer_backend_dir(service_path: &Path) -> Option<PathBuf> {
    let profile_dir = service_path.parent()?;
    let target_dir = profile_dir.parent()?;
    if target_dir.file_name()? != "target" {
        return None;
    }
    target_dir.parent().map(Path::to_path_buf)
}

fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

#[cfg(desktop)]
fn acquire_single_instance() -> Result<SingleInstance, String> {
    let (instance_name, port_file) = instance_key();
    let (native_mutex, already_running) = create_native_mutex(&instance_name)?;
    if already_running {
        close_native_mutex(native_mutex);
        notify_existing_instance(&port_file);
        std::process::exit(0);
    }

    let guard = InstanceGuard {
        native_mutex,
        port_file: port_file.clone(),
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .map_err(|error| format!("无法启动单实例通信端口：{error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("无法读取单实例通信端口：{error}"))?
        .port();
    fs::write(&port_file, port.to_string())
        .map_err(|error| format!("无法写入单实例端口文件 {}：{error}", port_file.display()))?;
    Ok(SingleInstance { guard, listener })
}

#[cfg(desktop)]
fn instance_key() -> (String, PathBuf) {
    let hash = instance_hash();
    (
        format!("Local\\ZhiweiApp-{hash:016x}"),
        env::temp_dir().join(format!("zhiwei-app-{hash:016x}.port")),
    )
}

#[cfg(desktop)]
fn instance_hash() -> u64 {
    let executable = env::current_exe().unwrap_or_else(|_| PathBuf::from("zhiwei-app.exe"));
    let normalized = normalize_path(&executable);
    normalized
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        })
}

#[cfg(desktop)]
fn webview_data_directory() -> PathBuf {
    env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join("Zhiwei")
        .join("WebView2")
        .join(format!("{:016x}", instance_hash()))
}

#[cfg(desktop)]
fn notify_existing_instance(port_file: &Path) -> bool {
    let deadline = Instant::now() + INSTANCE_FORWARD_TIMEOUT;
    while Instant::now() < deadline {
        let port = fs::read_to_string(port_file)
            .ok()
            .and_then(|value| value.trim().parse::<u16>().ok())
            .is_some_and(|port| {
                if let Ok(mut stream) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)) {
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
                    if stream.write_all(b"show").is_ok() {
                        return true;
                    }
                }
                false
            });
        if port {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}

#[cfg(desktop)]
fn start_instance_listener(listener: TcpListener, app: AppHandle) {
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            let mut command = [0u8; 16];
            let Ok(count) = stream.read(&mut command) else {
                continue;
            };
            if &command[..count] == b"show" {
                let app = app.clone();
                let handler_app = app.clone();
                let _ = app.run_on_main_thread(move || show_settings(&handler_app));
            }
        }
    });
}

#[cfg(windows)]
fn create_native_mutex(name: &str) -> Result<(isize, bool), String> {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 1, name.as_ptr()) };
    if handle.is_null() {
        return Err(format!("无法创建单实例互斥体（错误 {}）", unsafe {
            GetLastError()
        }));
    }
    Ok((
        handle as isize,
        unsafe { GetLastError() } == ERROR_ALREADY_EXISTS,
    ))
}

#[cfg(not(windows))]
fn create_native_mutex(_name: &str) -> Result<(isize, bool), String> {
    Ok((0, false))
}

#[cfg(windows)]
fn close_native_mutex(handle: isize) {
    if handle != 0 {
        use windows_sys::Win32::Foundation::CloseHandle;
        unsafe {
            CloseHandle(handle as _);
        }
    }
}

#[cfg(not(windows))]
fn close_native_mutex(_handle: isize) {}

fn install_panic_logger() {
    let log_path = env::temp_dir().join("zhiwei-app-panic.log");
    std::panic::set_hook(Box::new(move |panic_info| {
        if let Ok(mut log) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            let _ = writeln!(log, "{panic_info}");
        }
        eprintln!("{panic_info}");
    }));
}

#[cfg(desktop)]
fn show_settings(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("settings") {
        let result = window
            .show()
            .and_then(|_| window.unminimize())
            .and_then(|_| window.set_focus());
        #[cfg(debug_assertions)]
        eprintln!("show_settings result: {result:?}");
        #[cfg(not(debug_assertions))]
        let _ = result;
    } else {
        #[cfg(debug_assertions)]
        eprintln!("show_settings: no window named settings");
    }
}

#[cfg(windows)]
fn open_directory(path: &Path) -> Result<(), String> {
    Command::new("explorer.exe")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("无法打开目录 {}：{error}", path.display()))
}

#[cfg(not(windows))]
fn open_directory(_path: &Path) -> Result<(), String> {
    Err("当前平台不支持打开本地目录".to_string())
}

#[cfg(windows)]
fn reveal_file(path: &Path) -> Result<(), String> {
    if path.is_file() {
        Command::new("explorer.exe")
            .arg(format!("/select,{}", path.display()))
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("无法定位文件 {}：{error}", path.display()))
    } else {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        open_directory(parent)
    }
}

#[cfg(not(windows))]
fn reveal_file(_path: &Path) -> Result<(), String> {
    Err("当前平台不支持定位本地文件".to_string())
}

#[cfg(windows)]
fn open_env_file(path: &Path) -> Result<(), String> {
    Command::new("notepad.exe")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("无法打开配置文件 {}：{error}", path.display()))
}

#[cfg(not(windows))]
fn open_env_file(_path: &Path) -> Result<(), String> {
    Err("当前平台不支持打开配置文件".to_string())
}

#[tauri::command]
fn service_status(manager: State<'_, ServiceManager>) -> ServiceStatus {
    manager.snapshot()
}

#[tauri::command]
fn start_service(manager: State<'_, ServiceManager>) -> Result<ServiceStatus, String> {
    manager.start()
}

#[tauri::command]
fn stop_service(manager: State<'_, ServiceManager>) -> Result<ServiceStatus, String> {
    manager.stop()
}

#[tauri::command]
fn restart_service(manager: State<'_, ServiceManager>) -> Result<ServiceStatus, String> {
    manager.restart()
}

#[tauri::command]
fn open_data_folder(manager: State<'_, ServiceManager>) -> Result<(), String> {
    open_directory(&manager.working_dir)
}

#[tauri::command]
fn open_env_file_command(manager: State<'_, ServiceManager>) -> Result<(), String> {
    open_env_file(&manager.env_file)
}

#[tauri::command]
fn open_log_file(manager: State<'_, ServiceManager>) -> Result<(), String> {
    reveal_file(&manager.log_file_path())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ControlState {
    address: String,
}

#[derive(Debug, Deserialize)]
struct ControlHealth {
    pid: u32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SettingsPatch {
    expected_revision: i64,
    operator: String,
    changes: serde_json::Value,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ControlResult<T> {
    ok: bool,
    data: Option<T>,
    error: Option<String>,
}

fn control_call<T: for<'de> Deserialize<'de>>(
    manager: &ServiceManager,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> Result<T, String> {
    let state: ControlState = serde_json::from_str(
        &fs::read_to_string(&manager.control_state_file)
            .map_err(|error| format!("控制接口尚未就绪：{error}"))?,
    )
    .map_err(|error| format!("控制状态文件无效：{error}"))?;
    let token = fs::read_to_string(&manager.control_token_file)
        .map_err(|error| format!("无法读取控制 token：{error}"))?;
    let response = control_http(&state.address, method, path, token.trim(), body.as_ref())?;
    let (status, body) = parse_http_response(&response)?;
    if !(200..300).contains(&status) {
        return Err(format!("控制接口返回 {status}：{body}"));
    }
    serde_json::from_str(&body).map_err(|error| format!("控制接口响应无效：{error}"))
}

fn control_http(
    base: &str,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&serde_json::Value>,
) -> Result<String, String> {
    control_http_with_timeout(base, method, path, token, body, Duration::from_secs(5))
}

fn control_health_pid(state_file: &Path, token_file: &Path) -> Option<u32> {
    let state: ControlState = serde_json::from_str(&fs::read_to_string(state_file).ok()?).ok()?;
    let token = fs::read_to_string(token_file).ok()?;
    let response = control_http_with_timeout(
        &state.address,
        "GET",
        "/control/v1/health",
        token.trim(),
        None,
        Duration::from_millis(800),
    )
    .ok()?;
    let (status, body) = parse_http_response(&response).ok()?;
    if status != 200 {
        return None;
    }
    serde_json::from_str::<ControlHealth>(&body)
        .ok()
        .map(|health| health.pid)
}

fn control_http_with_timeout(
    base: &str,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&serde_json::Value>,
    timeout: Duration,
) -> Result<String, String> {
    let address = base
        .strip_prefix("http://")
        .ok_or_else(|| "控制接口只支持 loopback HTTP".to_string())?;
    let mut stream = TcpStream::connect(address)
        .map_err(|error| format!("无法连接控制接口 {address}：{error}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let body = body
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| format!("控制请求序列化失败：{error}"))?
        .unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("控制请求发送失败：{error}"))?;
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .map_err(|error| format!("控制响应读取失败：{error}"))?;
    Ok(response)
}

fn parse_http_response(response: &str) -> Result<(u16, String), String> {
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| "控制响应缺少 HTTP 头".to_string())?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| "控制响应状态码无效".to_string())?;
    Ok((status, body.to_string()))
}

#[tauri::command]
fn control_health(manager: State<'_, ServiceManager>) -> ControlResult<serde_json::Value> {
    match control_call::<serde_json::Value>(&manager, "GET", "/control/v1/health", None) {
        Ok(data) => ControlResult {
            ok: true,
            data: Some(data),
            error: None,
        },
        Err(error) => ControlResult {
            ok: false,
            data: None,
            error: Some(error),
        },
    }
}

#[tauri::command]
fn settings_view(manager: State<'_, ServiceManager>) -> ControlResult<serde_json::Value> {
    match control_call::<serde_json::Value>(&manager, "GET", "/control/v1/settings", None) {
        Ok(data) => ControlResult {
            ok: true,
            data: Some(data),
            error: None,
        },
        Err(error) => ControlResult {
            ok: false,
            data: None,
            error: Some(error),
        },
    }
}

#[tauri::command]
fn settings_schema(manager: State<'_, ServiceManager>) -> ControlResult<serde_json::Value> {
    match control_call::<serde_json::Value>(&manager, "GET", "/control/v1/settings/schema", None) {
        Ok(data) => ControlResult {
            ok: true,
            data: Some(data),
            error: None,
        },
        Err(error) => ControlResult {
            ok: false,
            data: None,
            error: Some(error),
        },
    }
}

/// 审计里的操作者标识：这个壳是谁。
///
/// 同一个应用壳跑在 Windows 与 Android 上，审计要能分清是哪一端改的。
#[cfg(target_os = "android")]
const OPERATOR: &str = "android";
#[cfg(not(target_os = "android"))]
const OPERATOR: &str = "windows";

#[tauri::command]
fn update_settings(
    manager: State<'_, ServiceManager>,
    expected_revision: i64,
    changes: serde_json::Value,
) -> ControlResult<serde_json::Value> {
    let body = serde_json::to_value(SettingsPatch {
        expected_revision,
        operator: OPERATOR.to_string(),
        changes,
    })
    .unwrap_or(serde_json::Value::Null);
    match control_call::<serde_json::Value>(&manager, "PATCH", "/control/v1/settings", Some(body)) {
        Ok(data) => ControlResult {
            ok: true,
            data: Some(data),
            error: None,
        },
        Err(error) => ControlResult {
            ok: false,
            data: None,
            error: Some(error),
        },
    }
}

#[tauri::command]
fn identity_overview(manager: State<'_, ServiceManager>) -> ControlResult<serde_json::Value> {
    match control_call::<serde_json::Value>(&manager, "GET", "/control/v1/identity", None) {
        Ok(data) => ControlResult {
            ok: true,
            data: Some(data),
            error: None,
        },
        Err(error) => ControlResult {
            ok: false,
            data: None,
            error: Some(error),
        },
    }
}

#[tauri::command]
fn identity_proposals(
    manager: State<'_, ServiceManager>,
    limit: Option<i64>,
) -> ControlResult<serde_json::Value> {
    let limit = limit.unwrap_or(50);
    let path = format!("/control/v1/identity/proposals?limit={limit}");
    match control_call::<serde_json::Value>(&manager, "GET", &path, None) {
        Ok(data) => ControlResult {
            ok: true,
            data: Some(data),
            error: None,
        },
        Err(error) => ControlResult {
            ok: false,
            data: None,
            error: Some(error),
        },
    }
}

#[tauri::command]
fn approve_identity_proposal(
    manager: State<'_, ServiceManager>,
    proposal_id: String,
    explicit_consent: bool,
) -> ControlResult<serde_json::Value> {
    let path = format!("/control/v1/identity/proposals/{proposal_id}/approve");
    let body = serde_json::json!({ "operator": OPERATOR, "explicitConsent": explicit_consent });
    match control_call::<serde_json::Value>(&manager, "POST", &path, Some(body)) {
        Ok(data) => ControlResult {
            ok: true,
            data: Some(data),
            error: None,
        },
        Err(error) => ControlResult {
            ok: false,
            data: None,
            error: Some(error),
        },
    }
}

#[tauri::command]
fn reject_identity_proposal(
    manager: State<'_, ServiceManager>,
    proposal_id: String,
) -> ControlResult<serde_json::Value> {
    let path = format!("/control/v1/identity/proposals/{proposal_id}/reject");
    let body = serde_json::json!({ "operator": OPERATOR });
    match control_call::<serde_json::Value>(&manager, "POST", &path, Some(body)) {
        Ok(data) => ControlResult {
            ok: true,
            data: Some(data),
            error: None,
        },
        Err(error) => ControlResult {
            ok: false,
            data: None,
            error: Some(error),
        },
    }
}

#[tauri::command]
fn rollback_identity(
    manager: State<'_, ServiceManager>,
    version: Option<i64>,
) -> ControlResult<serde_json::Value> {
    let body = serde_json::json!({ "operator": OPERATOR, "version": version });
    match control_call::<serde_json::Value>(
        &manager,
        "POST",
        "/control/v1/identity/rollback",
        Some(body),
    ) {
        Ok(data) => ControlResult {
            ok: true,
            data: Some(data),
            error: None,
        },
        Err(error) => ControlResult {
            ok: false,
            data: None,
            error: Some(error),
        },
    }
}

#[tauri::command]
fn trigger_evolution(manager: State<'_, ServiceManager>) -> ControlResult<serde_json::Value> {
    match control_call::<serde_json::Value>(&manager, "POST", "/control/v1/identity/evolve", None) {
        Ok(data) => ControlResult {
            ok: true,
            data: Some(data),
            error: None,
        },
        Err(error) => ControlResult {
            ok: false,
            data: None,
            error: Some(error),
        },
    }
}

#[cfg(desktop)]
fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "打开知微", true, None::<&str>)?;
    let start = MenuItem::with_id(app, "start", "启动通道", true, None::<&str>)?;
    let restart = MenuItem::with_id(app, "restart", "重启通道", true, None::<&str>)?;
    let stop = MenuItem::with_id(app, "stop", "停止通道", true, None::<&str>)?;
    let logs = MenuItem::with_id(app, "logs", "查看日志", true, None::<&str>)?;
    let folder = MenuItem::with_id(app, "folder", "打开程序目录", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出知微", true, None::<&str>)?;
    let first_separator = PredefinedMenuItem::separator(app)?;
    let second_separator = PredefinedMenuItem::separator(app)?;
    let third_separator = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(
        app,
        &[
            &open,
            &first_separator,
            &start,
            &restart,
            &stop,
            &second_separator,
            &logs,
            &folder,
            &third_separator,
            &quit,
        ],
    )?;

    let mut tray = TrayIconBuilder::with_id("zhiwei")
        .tooltip("知微 Zhiwei")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show_settings(app),
            "start" => {
                let manager = app.state::<ServiceManager>();
                let _ = manager.start();
            }
            "restart" => {
                let manager = app.state::<ServiceManager>();
                let _ = manager.restart();
            }
            "stop" => {
                let manager = app.state::<ServiceManager>();
                let _ = manager.stop();
            }
            "logs" => {
                let manager = app.state::<ServiceManager>();
                let _ = reveal_file(&manager.supervisor.plan().log_file);
            }
            "folder" => {
                let manager = app.state::<ServiceManager>();
                let _ = open_directory(&manager.working_dir);
            }
            "quit" => {
                let manager = app.state::<ServiceManager>();
                let _ = manager.stop();
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_settings(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

#[cfg(target_os = "android")]
struct EmbeddedService {
    shutdown: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

#[cfg(target_os = "android")]
impl Drop for EmbeddedService {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.lock().ok().and_then(|mut g| g.take()) {
            let _ = tx.send(());
        }
    }
}

#[cfg(target_os = "android")]
fn start_embedded_service(app: &AppHandle) -> Result<(EmbeddedService, ServiceManager), String> {
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("无法获取 Android app_data_dir：{e}"))?;
    let logs_dir = data_dir.join("logs");
    fs::create_dir_all(&logs_dir).map_err(|e| format!("无法创建日志目录：{e}"))?;

    // 在 Config::get() 首次读取前注入 Android 应用私有目录。
    env::set_var("SMART_ASSISTANT_DB", data_dir.join("smart_assistant.db"));
    env::set_var("CONTROL_STATE_FILE", logs_dir.join("control.json"));
    env::set_var("CONTROL_TOKEN_FILE", logs_dir.join("control.token"));
    env::set_var("CONTROL_ENABLED", "1");
    env::set_var("CONTROL_ADDR", "127.0.0.1:0");

    let manager = ServiceManager::for_embedded(&data_dir, &logs_dir);

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to build tokio runtime");
        if let Err(err) = rt.block_on(smart_assistant::service::run_service(rx)) {
            eprintln!("embedded zhiwei-service exited with error: {err}");
        }
    });

    Ok((
        EmbeddedService {
            shutdown: std::sync::Mutex::new(Some(tx)),
        },
        manager,
    ))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    install_panic_logger();
    #[cfg(desktop)]
    let instance = acquire_single_instance().unwrap_or_else(|error| {
        panic!("failed to initialize single instance: {error}");
    });
    let builder = tauri::Builder::default().setup(move |app| {
        #[cfg(desktop)]
        {
            let SingleInstance { guard, listener } = instance;
            app.manage(guard);
            start_instance_listener(listener, app.handle().clone());
            let manager = ServiceManager::discover().map_err(std::io::Error::other)?;
            app.manage(manager.clone());
            WebviewWindowBuilder::new(app, "settings", WebviewUrl::App("index.html".into()))
                .title("知微 Zhiwei")
                .inner_size(820.0, 720.0)
                .min_inner_size(640.0, 560.0)
                .center()
                .visible(false)
                .resizable(true)
                .data_directory(webview_data_directory())
                .build()?;
            build_tray(app)?;
            if env::var_os("ZHIWEI_SHOW_ON_START").is_some() {
                show_settings(app.handle());
            }

            // 开发态（tauri dev / debug 构建）不自启：service 由开发者先手动拉起，
            // 桌面壳只当 UI 并识别外部进程。发布版维持托管自启。
            if !cfg!(debug_assertions) {
                let _ = manager.start();
            }
            let app_handle = app.handle().clone();
            thread::spawn(move || loop {
                thread::sleep(Duration::from_secs(2));
                let status = manager.tick();
                let _ = app_handle.emit(SERVICE_STATUS_EVENT, status);
            });
        }
        #[cfg(target_os = "android")]
        {
            let (embedded, manager) =
                start_embedded_service(app.handle()).map_err(std::io::Error::other)?;
            app.manage(embedded);
            app.manage(manager);
            WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                .title("知微 Zhiwei")
                .build()?;
        }
        Ok(())
    });

    #[cfg(desktop)]
    let builder = builder.on_window_event(|window, event| {
        if window.label() == "settings" {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        }
    });

    builder
        .invoke_handler(tauri::generate_handler![
            service_status,
            start_service,
            stop_service,
            restart_service,
            open_data_folder,
            open_env_file_command,
            open_log_file,
            control_health,
            settings_view,
            settings_schema,
            update_settings,
            identity_overview,
            identity_proposals,
            approve_identity_proposal,
            reject_identity_proposal,
            rollback_identity,
            trigger_evolution
        ])
        .run(tauri::generate_context!())
        .expect("failed to run Zhiwei app");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_directory_is_inferred_from_cargo_output() {
        let path = Path::new(r"D:\repo\backend\target\release\zhiwei-service.exe");
        assert_eq!(
            infer_backend_dir(path),
            Some(PathBuf::from(r"D:\repo\backend"))
        );
        assert_eq!(
            infer_backend_dir(Path::new(r"D:\Zhiwei\zhiwei-service.exe")),
            None
        );
    }

    #[test]
    fn parses_control_http_status_and_json_body() {
        let response = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"ok\":true}";
        assert_eq!(
            parse_http_response(response).unwrap(),
            (200, "{\"ok\":true}".to_string())
        );
    }

    #[test]
    fn rejects_control_response_without_headers() {
        assert!(parse_http_response("not-http").is_err());
    }

    #[test]
    fn service_resolution_prefers_matching_build_profile() {
        let root =
            std::env::temp_dir().join(format!("zhiwei-service-resolve-{}", std::process::id()));
        let base = root
            .join("app")
            .join("src-tauri")
            .join("target")
            .join("debug");
        let debug = root
            .join("backend")
            .join("target")
            .join("debug")
            .join("zhiwei-service.exe");
        let release = root
            .join("backend")
            .join("target")
            .join("release")
            .join("zhiwei-service.exe");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(debug.parent().unwrap()).unwrap();
        fs::create_dir_all(release.parent().unwrap()).unwrap();
        fs::write(&debug, b"debug").unwrap();
        fs::write(&release, b"release").unwrap();

        assert_eq!(
            find_service_in_profiles(&base, &["debug", "release"]),
            Some(debug.clone())
        );
        assert_eq!(
            find_service_in_profiles(&base, &["release", "debug"]),
            Some(release.clone())
        );

        let paths = service_image_paths(&debug);
        assert!(paths.contains(&debug));
        assert!(paths.contains(&release));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn control_health_reports_running_service_pid() {
        let root =
            std::env::temp_dir().join(format!("zhiwei-control-health-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let pid = std::process::id();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request);
            let body = format!("{{\"status\":\"ok\",\"pid\":{pid},\"version\":\"test\"}}");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });

        let state_file = root.join("control.json");
        let token_file = root.join("control.token");
        fs::write(&state_file, format!("{{\"address\":\"{address}\"}}")).unwrap();
        fs::write(&token_file, "test-token").unwrap();
        assert_eq!(control_health_pid(&state_file, &token_file), Some(pid));

        server.join().unwrap();
        fs::remove_dir_all(&root).unwrap();
    }
}
