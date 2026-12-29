use std::sync::Arc;
use std::time::Duration;

use tokio::sync::oneshot;

use crate::config::Config;
use crate::App;

/// 优雅收尾上限：超过直接返回（阻塞线程池里的 LLM 调用无法被 abort 中断）。
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// 启动后端全部常驻任务，阻塞直到 `shutdown` 收到信号或被 drop。
///
/// 调用方负责提前完成日志/dotenv 初始化（如 `utils::runtime::bootstrap()`），
/// 以及把工作目录/环境变量指向对应的数据目录。
pub async fn run_service(mut shutdown: oneshot::Receiver<()>) -> Result<(), String> {
    let cfg = Config::get();

    // 初始化数据库（控制接口、CLI 与本进程共享同一个 smart_assistant.db）。
    let start = std::time::Instant::now();
    let app =
        Arc::new(App::new(&cfg.db_path).map_err(|e| format!("failed to open database: {e}"))?);
    app.initialize_runtime_settings(chrono::Utc::now())
        .map_err(|e| format!("failed to initialize runtime settings: {e}"))?;
    tracing::info!(
        db = %cfg.db_path,
        elapsed_ms = start.elapsed().as_millis() as u64,
        "database ready"
    );

    // MCP 服务器预热：拉起子进程、取回工具表。失败只记日志——MCP 不可用不该挡住通道起来。
    if cfg.mcp_enabled {
        let _ = tokio::task::spawn_blocking(crate::mcp::warmup).await;
    }

    // 各长驻循环的句柄：退出时统一 abort 收尾。
    let mut handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    // Telegram 长轮询：TELEGRAM_BOT_TOKEN 非空且 TELEGRAM_ENABLED != 0 时启动。
    #[cfg(feature = "telegram")]
    if cfg.telegram_enabled && !cfg.telegram_bot_token.trim().is_empty() {
        tracing::info!("TELEGRAM_ENABLED + TELEGRAM_BOT_TOKEN 已配置，启动 Telegram 长轮询");
        handles.push(tokio::spawn(crate::channels::telegram::run(
            app.chat.clone(),
            app.session.clone(),
            app.identity.clone(),
        )));
        // 失败轮次重试扫表：与长轮询并列，静默重试待重试队列里的轮次。
        handles.push(tokio::spawn(crate::channels::telegram::run_retry_sweep(
            app.chat.clone(),
            app.session.clone(),
        )));
    }

    // 微信 iLink 通道：无 token 且未启用时内部静默跳过；启用后首次启动需扫码。
    #[cfg(feature = "ilink")]
    {
        handles.push(tokio::spawn(crate::channels::ilink::run(
            app.chat.clone(),
            app.session.clone(),
        )));
    }

    // 意图判定引擎常驻；是否开口由数据库中的运行时配置每轮决定。
    #[cfg(any(feature = "telegram", feature = "ilink"))]
    handles.push(tokio::spawn(crate::core::proactive::run(
        app.chat.clone(),
        app.session.clone(),
        Arc::new(crate::channels::ChannelsPusher),
    )));

    // 身份演化常驻；开关和周期来自数据库运行时配置，每轮重新读取。
    handles.push(tokio::spawn(app.identity_evolution.clone().run_scheduled(
        app.session.clone(),
        cfg.identity_evolution_interval_hours,
    )));

    // 本地控制接口：桌面 / Linux / Android 客户端的唯一配置入口。
    {
        let settings = app.settings.clone();
        let db = app.db.clone();
        let sessions = app.session.clone();
        let evolution = app.identity_evolution.clone();
        let addr = cfg.control_addr.clone();
        let state_file = cfg.control_state_file.clone();
        let token_file = cfg.control_token_file.clone();
        let enabled = cfg.control_enabled;
        handles.push(tokio::spawn(async move {
            if let Err(error) = crate::control::serve(crate::control::ServeParams {
                settings,
                db,
                sessions,
                evolution,
                enabled,
                addr,
                state_file,
                token_file,
            })
            .await
            {
                tracing::error!(error = %error, "本地控制接口退出");
            }
        }));
    }

    tracing::info!(
        revision = app.settings.current().revision,
        "运行时配置已加载（数据库优先，.env 仅首次初始化）"
    );

    let _ = (&mut shutdown).await;
    tracing::info!("收到退出信号，开始收尾");

    for h in &handles {
        h.abort();
    }
    let deadline = tokio::time::sleep(SHUTDOWN_GRACE);
    tokio::pin!(deadline);
    for h in handles {
        tokio::select! {
            _ = h => {}
            _ = &mut deadline => break,
        }
    }

    // MCP 子进程收尾：宿主退出后不该继续占着端口与显存。
    crate::mcp::shutdown();
    tracing::info!("zhiwei-service 退出完毕");
    Ok(())
}
