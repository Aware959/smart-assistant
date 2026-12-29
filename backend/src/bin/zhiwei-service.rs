//! 通道守护进程：telegram / iLink 长轮询 + 意图主动开口。
//!
//! 唯一的后端常驻进程：收消息 → 调主线聊天服务 → 回消息，`INTENT_ENABLED=1`
//! 时按节奏主动开口；同时挂本地控制接口（面板 / CLI 经它读写运行时配置）。
//! 同一份配置（.env / smart_assistant.db）下，只跑这一个 exe 即可。
//!
//! 退出语义（Ctrl+C / Ctrl+Break）：
//! - 第一次信号：触发优雅收尾——abort 各轮询循环任务、按句柄有界等待；
//! - 第二次信号 或 收尾超时（[`SHUTDOWN_GRACE`]）：强制退出。

use std::sync::atomic::{AtomicU32, Ordering};
#[cfg(not(target_os = "android"))]
use std::sync::Mutex;

use smart_assistant::service::run_service;
use smart_assistant::utils::runtime::bootstrap;
use smart_assistant::utils::version;
use tokio::sync::oneshot;

/// 退出信号计数：第一次触发优雅收尾，第二次直接强制退出。
static EXIT_SIGNAL_COUNT: AtomicU32 = AtomicU32::new(0);

#[tokio::main]
async fn main() {
    if std::env::args().any(|arg| arg == "--version") {
        println!("{}", version::display());
        return;
    }

    // 启动脚手架：panic hook + dotenv + 文本/链路日志 + 心跳探针。
    let _rt = bootstrap();

    tracing::info!("zhiwei-service 通道守护启动中，Ctrl+C / Ctrl+Break 退出");

    // 退出信号：非 Android 走 ctrlc（在 Windows 下同时捕获 Ctrl+C 与 Ctrl+Break）；
    // Android 独立二进制改走 tokio::signal::ctrl_c。
    let (sig_tx, sig_rx) = oneshot::channel::<()>();
    #[cfg(not(target_os = "android"))]
    {
        let sig_tx = Mutex::new(Some(sig_tx));
        ctrlc::set_handler(move || {
            let n = EXIT_SIGNAL_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
            if n >= 2 {
                eprintln!("[zhiwei-service] 收到第二次退出信号，强制退出");
                std::process::exit(130);
            }
            if let Some(tx) = sig_tx.lock().ok().and_then(|mut g| g.take()) {
                let _ = tx.send(());
            }
        })
        .expect("failed to install ctrl_c/ctrl_break handler");
    }
    #[cfg(target_os = "android")]
    {
        tokio::spawn(async move {
            let mut sig_tx = Some(sig_tx);
            loop {
                if tokio::signal::ctrl_c().await.is_err() {
                    break;
                }
                let n = EXIT_SIGNAL_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                if n >= 2 {
                    eprintln!("[zhiwei-service] 收到第二次退出信号，强制退出");
                    std::process::exit(130);
                }
                if let Some(tx) = sig_tx.take() {
                    let _ = tx.send(());
                }
            }
        });
    }

    let handle = tokio::spawn(run_service(sig_rx));

    match handle.await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::error!(error = %error, "zhiwei-service 启动失败");
            std::process::exit(1);
        }
        Err(error) => {
            tracing::error!(error = %error, "zhiwei-service 任务崩溃");
            std::process::exit(1);
        }
    }
}
