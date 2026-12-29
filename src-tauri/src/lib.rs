mod commands;
mod job_object;
mod models;
mod monitor;
mod static_server;
mod terminal;
mod tools;

use models::AppState;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Manager, WindowEvent};

fn show_main_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// 对外命令清单。正式运行时与端到端测试共用这一份：测试因此走的就是真实的注册路径。
/// 这里漏掉一个命令，编译期发现不了，只会在前端调用时才报「命令不存在」
fn register_commands<R: tauri::Runtime>(builder: tauri::Builder<R>) -> tauri::Builder<R> {
    builder.invoke_handler(tauri::generate_handler![
        commands::load_apps,
        commands::list_apps,
        commands::add_app,
        commands::update_app,
        commands::delete_app,
        commands::start_app,
        commands::stop_app,
        commands::restart_app,
        commands::stop_all_apps,
        commands::start_all_apps,
        commands::start_auto_start_apps,
        commands::update_sort_order,
        commands::get_groups,
        commands::export_config,
        commands::import_config,
        monitor::refresh_all,
        monitor::get_health_states,
        commands::get_app_logs,
        commands::clear_app_logs,
        commands::open_log_dir,
        commands::open_app_work_dir,
        terminal::open_app_terminal,
        commands::get_monitoring,
        commands::toggle_monitoring,
        commands::get_metrics,
        commands::get_app_runtime_info,
        commands::get_system_info,
        tools::tool_find_process,
        tools::tool_find_port,
        tools::tool_kill_pid,
        tools::tool_read_hosts,
        tools::tool_write_hosts,
        tools::tool_flush_dns,
    ])
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        // 单实例：窗口关闭只是隐藏到托盘，防止用户再次启动快捷方式时出现第二个进程
        // 同时操作同一份配置文件互相覆盖，导致配置"丢失"
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .setup(|app| {
            // 配置目录解析失败（例如受限环境下没有 USERPROFILE）时逐级回退，
            // 而不是让整个程序在启动阶段 panic
            let mut fallback_note: Option<std::path::PathBuf> = None;
            let data_dir = match app.path().home_dir() {
                Ok(home) => home.join(".app-m"),
                Err(_) => {
                    let fallback = std::env::var_os("USERPROFILE")
                        .map(std::path::PathBuf::from)
                        .or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from))
                        .unwrap_or_else(std::env::temp_dir);
                    fallback_note = Some(fallback.clone());
                    fallback.join(".app-m")
                }
            };
            let data_dir = data_dir.to_string_lossy().to_string();

            std::fs::create_dir_all(&data_dir).ok();
            if let Some(path) = fallback_note.as_ref() {
                crate::models::append_error_log(
                    std::path::Path::new(&data_dir),
                    &format!("无法解析用户主目录，配置文件改存 {:?}", path),
                );
            }

            app.manage(AppState::new(data_dir));

            // 系统托盘：左键单击显示主窗口，菜单提供显示/退出
            let show_item = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &quit_item])?;

            let mut tray_builder = TrayIconBuilder::new();
            if let Some(icon) = app.default_window_icon() {
                tray_builder = tray_builder.icon(icon.clone());
            }

            tray_builder
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => show_main_window(app),
                    "quit" => {
                        if let Some(state) = app.try_state::<AppState>() {
                            state.cleanup();
                        }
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
                        show_main_window(tray.app_handle());
                    }
                })
                .build(app)?;

            // 常驻监控任务：退出检测、自动重启、指标采样、就绪探测与健康检查都在
            // 后端执行，不再依赖前端轮询，因此隐藏到托盘或 WebView 异常都不影响管理能力
            monitor::start_monitor(app.handle().clone());

            Ok(())
        });

    register_commands(builder)
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                // 关闭窗口时隐藏到系统托盘，应用继续在后台运行
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
