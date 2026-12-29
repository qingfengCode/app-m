//! 在应用目录下调起一个独立的交互式命令行窗口。

use crate::models::{AppState, CommandResult};
use tauri::State;

/// 在应用工作目录（静态服务器为文件根目录）打开命令行，不执行应用的启动命令。
/// 路径与环境变量都取后端保存的配置，前端只传应用 id。
#[tauri::command(async)]
pub fn open_app_terminal(
    state: State<'_, AppState>,
    id: String,
) -> Result<CommandResult<String>, String> {
    open_terminal_platform(state, id)
}

#[cfg(target_os = "windows")]
fn open_terminal_platform(
    state: State<'_, AppState>,
    id: String,
) -> Result<CommandResult<String>, String> {
    windows_impl::open_terminal(state, id)
}

#[cfg(not(target_os = "windows"))]
fn open_terminal_platform(
    _state: State<'_, AppState>,
    _id: String,
) -> Result<CommandResult<String>, String> {
    Ok(CommandResult::error("当前平台暂不支持调起命令行"))
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use super::*;
    use crate::commands::{configured_work_dir, log_error, validate_work_dir};
    use crate::models::{AppConfig, AppType};
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, CREATE_NEW_CONSOLE, CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION,
        STARTUPINFOW,
    };

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct TerminalLaunch {
        dir: PathBuf,
        env_vars: Vec<(String, String)>,
    }

    pub fn open_terminal(
        state: State<'_, AppState>,
        id: String,
    ) -> Result<CommandResult<String>, String> {
        let config = {
            let apps = state.apps.lock().unwrap();
            let Some(instance) = apps.get(&id) else {
                return Ok(CommandResult::error("应用不存在"));
            };
            instance.config.clone()
        };

        let result = open_terminal_with_config(&config, spawn_interactive_cmd);
        if let Err(ref msg) = result {
            log_error(&state, msg);
        }
        result
    }

    /// 把「校验与组装」同「真正拉起窗口」分开，测试可以用假 launcher 验证成功路径而不弹窗
    fn open_terminal_with_config<F>(
        config: &AppConfig,
        spawn: F,
    ) -> Result<CommandResult<String>, String>
    where
        F: FnOnce(&TerminalLaunch) -> io::Result<()>,
    {
        let launch = match prepare_terminal_launch(config) {
            Ok(launch) => launch,
            Err(msg) => return Ok(CommandResult::error(msg)),
        };
        let dir = launch.dir.to_string_lossy().into_owned();
        spawn(&launch).map_err(|e| format!("打开命令行失败: {}", e))?;
        Ok(CommandResult::success(dir))
    }

    fn prepare_terminal_launch(config: &AppConfig) -> Result<TerminalLaunch, String> {
        let configured_dir = configured_work_dir(config);
        let dir_text = configured_dir.trim();
        // cmd.exe 遇到 UNC 当前目录会退回系统目录启动，宁可明确拒绝也不要把用户带到错误位置
        if dir_text.starts_with(r"\\") || dir_text.starts_with("//") {
            return Err(format!(
                "命令行不支持 UNC 网络路径，请映射为盘符后重试: {}",
                dir_text
            ));
        }
        let dir = validate_work_dir(dir_text)?;

        let mut env_vars = if config.app_type == AppType::Command {
            config
                .env_vars
                .as_ref()
                .map(|vars| {
                    vars.iter()
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        env_vars.sort_by(|(a, _), (b, _)| a.cmp(b));
        for (key, value) in &env_vars {
            validate_env_pair(key, value)?;
        }

        Ok(TerminalLaunch { dir, env_vars })
    }

    fn validate_env_pair(key: &str, value: &str) -> Result<(), String> {
        if key.is_empty() || key.contains('=') || key.contains('\0') {
            return Err(format!("环境变量名无效: {:?}", key));
        }
        if value.contains('\0') {
            return Err(format!("环境变量值包含无效字符: {}", key));
        }
        Ok(())
    }

    /// Windows 环境块要求按变量名不区分大小写排序、UTF-16 编码并以双 NUL 结尾。
    /// 同名变量不区分大小写覆盖，避免同时存在 `Path` 与 `PATH` 两份值。
    fn build_environment_block(
        base: Vec<(OsString, OsString)>,
        overrides: &[(String, String)],
    ) -> Result<Vec<u16>, String> {
        let mut entries: Vec<(OsString, OsString)> = base
            .into_iter()
            .filter(|(key, value)| {
                let key = key.to_string_lossy();
                // 跳过 `=C:` 这类 Windows 内部驱动器当前目录项，以及含 NUL 的无效项
                !key.is_empty()
                    && !key.contains('=')
                    && !key.contains('\0')
                    && !value.to_string_lossy().contains('\0')
            })
            .collect();

        for (key, value) in overrides {
            validate_env_pair(key, value)?;
            if let Some(existing) = entries
                .iter_mut()
                .find(|(existing_key, _)| existing_key.to_string_lossy().eq_ignore_ascii_case(key))
            {
                existing.0 = OsString::from(key);
                existing.1 = OsString::from(value);
            } else {
                entries.push((OsString::from(key), OsString::from(value)));
            }
        }

        entries.sort_by(|(a, _), (b, _)| {
            let a_upper = a.to_string_lossy().to_uppercase();
            let b_upper = b.to_string_lossy().to_uppercase();
            a_upper
                .cmp(&b_upper)
                .then_with(|| a.to_string_lossy().cmp(&b.to_string_lossy()))
        });

        let empty = entries.is_empty();
        let mut block = Vec::new();
        for (key, value) in entries {
            block.extend(key.encode_wide());
            block.push(b'=' as u16);
            block.extend(value.encode_wide());
            block.push(0);
        }
        block.push(0);
        if empty {
            block.push(0);
        }
        Ok(block)
    }

    fn wide_null(value: &OsStr) -> Vec<u16> {
        let mut wide: Vec<u16> = value.encode_wide().collect();
        wide.push(0);
        wide
    }

    fn system_cmd_path() -> io::Result<PathBuf> {
        let mut buffer = vec![0u16; 260];
        loop {
            // SAFETY: buffer 在循环期间始终是可写的有效缓冲区，长度按 u16 元素数传入
            let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
            if len == 0 {
                return Err(io::Error::last_os_error());
            }
            if (len as usize) < buffer.len() {
                let root = PathBuf::from(OsString::from_wide(&buffer[..len as usize]));
                return Ok(root.join("cmd.exe"));
            }
            // 缓冲区不足时 API 返回所需大小（含结尾 NUL）
            buffer.resize(len as usize + 1, 0);
        }
    }

    fn quoted_program_command_line(cmd_path: &Path) -> Vec<u16> {
        wide_null(&OsString::from(format!(
            "\"{}\"",
            cmd_path.to_string_lossy()
        )))
    }

    fn terminal_creation_flags() -> u32 {
        CREATE_NEW_CONSOLE | CREATE_UNICODE_ENVIRONMENT
    }

    fn spawn_interactive_cmd(launch: &TerminalLaunch) -> io::Result<()> {
        let cmd_path = system_cmd_path()?;
        let cmd_path_wide = wide_null(cmd_path.as_os_str());
        let mut command_line = quoted_program_command_line(&cmd_path);
        let current_dir_wide = wide_null(launch.dir.as_os_str());
        let env_block = build_environment_block(std::env::vars_os().collect(), &launch.env_vars)
            .map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))?;

        // SAFETY: STARTUPINFOW / PROCESS_INFORMATION 由系统按结构体大小填充；命令行是可写且
        // 以 NUL 结尾的缓冲区；环境块是双 NUL 结尾的 UTF-16 缓冲区。STARTUPINFO 不设置
        // STARTF_USESTDHANDLES，也不继承句柄，让新控制台自行绑定标准输入输出。
        unsafe {
            let mut startup_info: STARTUPINFOW = std::mem::zeroed();
            startup_info.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            let mut process_info: PROCESS_INFORMATION = std::mem::zeroed();

            // CREATE_NEW_CONSOLE 保证即使开发版 App-M 从终端启动，也弹出独立窗口而不是抢占原终端；
            // 不加 CREATE_NO_WINDOW / DETACHED_PROCESS，也不加入 App-M 的 Job Object。
            let created = CreateProcessW(
                cmd_path_wide.as_ptr(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                terminal_creation_flags(),
                env_block.as_ptr() as *const core::ffi::c_void,
                current_dir_wide.as_ptr(),
                &startup_info,
                &mut process_info,
            );
            if created == 0 {
                return Err(io::Error::last_os_error());
            }

            // 立即关闭进程和线程句柄（CloseHandle 不会结束进程），不保存 PID/Child、
            // 不写 state.children，因此应用停止、管理器退出与 cleanup 都不会波及该窗口。
            CloseHandle(process_info.hThread);
            CloseHandle(process_info.hProcess);
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::models::test_support::command_app;
        use crate::models::{create_app_config, AppType, StaticServerConfig};
        use std::collections::HashMap;

        struct TestDir(PathBuf);

        impl TestDir {
            fn new(tag: &str) -> Self {
                let unique = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                let path = std::env::temp_dir().join(format!(
                    "app-m-terminal-{tag}-{}-{unique}",
                    std::process::id()
                ));
                std::fs::create_dir_all(&path).unwrap();
                Self(path)
            }

            fn path(&self) -> &Path {
                &self.0
            }
        }

        impl Drop for TestDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        fn decode_environment_block(block: &[u16]) -> Vec<String> {
            let mut entries = Vec::new();
            let mut current = Vec::new();
            for &unit in block {
                if unit == 0 {
                    if current.is_empty() {
                        break;
                    }
                    entries.push(String::from_utf16(&current).unwrap());
                    current.clear();
                } else {
                    current.push(unit);
                }
            }
            entries
        }

        #[test]
        fn environment_block_overrides_case_insensitively_and_is_sorted() {
            let base = vec![
                (OsString::from("Path"), OsString::from("old-path")),
                (OsString::from("KEEP"), OsString::from("yes")),
                (OsString::from("=C:"), OsString::from("C:\\internal")),
            ];
            let overrides = vec![
                ("path".to_string(), "new-path".to_string()),
                ("APP_LABEL".to_string(), "中文值".to_string()),
            ];
            let block = build_environment_block(base, &overrides).unwrap();
            assert_eq!(*block.last().unwrap(), 0);
            assert_eq!(block[block.len() - 2], 0);

            let entries = decode_environment_block(&block);
            assert_eq!(
                entries,
                vec![
                    "APP_LABEL=中文值".to_string(),
                    "KEEP=yes".to_string(),
                    "path=new-path".to_string(),
                ],
                "同名变量应覆盖、内部 =C: 项应剔除且结果不区分大小写排序: {entries:?}"
            );

            let empty = build_environment_block(Vec::new(), &[]).unwrap();
            assert_eq!(empty, vec![0, 0]);
        }

        #[test]
        fn invalid_environment_entries_are_rejected_before_spawning() {
            for (key, value) in [("", "x"), ("A=B", "x"), ("A\0B", "x"), ("A", "x\0y")] {
                assert!(
                    build_environment_block(Vec::new(), &[(key.to_string(), value.to_string())])
                        .is_err(),
                    "应拒绝 {:?} = {:?}",
                    key,
                    value
                );
            }
        }

        #[test]
        fn command_line_quotes_program_path_and_has_no_shell_command_argument() {
            let path = Path::new(r"C:\Windows\System32\cmd.exe");
            let wide = quoted_program_command_line(path);
            assert_eq!(*wide.last().unwrap(), 0);
            let text = String::from_utf16(&wide[..wide.len() - 1]).unwrap();
            assert_eq!(text, r#""C:\Windows\System32\cmd.exe""#);
        }

        #[test]
        fn terminal_launch_uses_trimmed_work_dir_and_configured_env() {
            let temp = TestDir::new("launch_success");
            let work_dir = temp.path().join("带空格的项目目录");
            std::fs::create_dir_all(&work_dir).unwrap();

            let mut params = command_app("终端", "npm run dev");
            params.work_dir = Some(format!("  {}  ", work_dir.to_string_lossy()));
            params.env_vars = Some(HashMap::from([(
                "APP_TERMINAL_ENV".to_string(),
                "hello world".to_string(),
            )]));
            let config = create_app_config(params, 0);

            let mut captured = None;
            let result = open_terminal_with_config(&config, |launch| {
                captured = Some(launch.clone());
                Ok(())
            })
            .expect("假 launcher 不应失败");
            assert_eq!(result.code, 0, "{}", result.msg);
            let expected_dir = work_dir.to_string_lossy().into_owned();
            assert_eq!(result.data.as_deref(), Some(expected_dir.as_str()));

            let launch = captured.expect("应调用 launcher");
            assert_eq!(launch.dir, work_dir);
            assert_eq!(
                launch.env_vars,
                vec![("APP_TERMINAL_ENV".to_string(), "hello world".to_string())]
            );
        }

        #[test]
        fn terminal_launch_rejects_bad_directories_without_calling_launcher() {
            let temp = TestDir::new("bad_dir");
            let file_path = temp.path().join("not-a-dir.txt");
            std::fs::write(&file_path, b"file").unwrap();

            let mut params = command_app("终端", "echo hi");
            params.work_dir = Some(file_path.to_string_lossy().into_owned());
            let config = create_app_config(params, 0);
            let result =
                open_terminal_with_config(&config, |_| panic!("目录校验失败时不应调用 launcher"))
                    .unwrap();
            assert_eq!(result.code, -1);
            assert!(result.msg.contains("工作目录不是文件夹"), "{}", result.msg);

            let mut missing = config.clone();
            missing.work_dir = Some(temp.path().join("missing").to_string_lossy().into_owned());
            let result =
                open_terminal_with_config(&missing, |_| panic!("目录不存在时不应调用 launcher"))
                    .unwrap();
            assert_eq!(result.code, -1);
            assert!(result.msg.contains("工作目录不存在"), "{}", result.msg);
        }

        #[test]
        fn static_server_uses_root_dir_without_stale_command_env() {
            let temp = TestDir::new("static_root");
            let command_dir = temp.path().join("command");
            let root_dir = temp.path().join("static-root");
            std::fs::create_dir_all(&command_dir).unwrap();
            std::fs::create_dir_all(&root_dir).unwrap();

            let mut config = create_app_config(command_app("终端", "echo hi"), 0);
            config.app_type = AppType::StaticServer;
            config.work_dir = Some(command_dir.to_string_lossy().into_owned());
            config.env_vars = Some(HashMap::from([("STALE".into(), "1".into())]));
            config.static_server = Some(StaticServerConfig {
                port: 18080,
                root_dir: root_dir.to_string_lossy().into_owned(),
                spa_mode: false,
                index_file: "index.html".into(),
                proxy_rules: Vec::new(),
                allow_lan: false,
            });

            let launch = prepare_terminal_launch(&config).unwrap();
            assert_eq!(launch.dir, root_dir);
            assert!(launch.env_vars.is_empty());
        }

        #[test]
        fn spawn_failure_keeps_specific_reason_and_unc_is_explained() {
            let temp = TestDir::new("spawn_error");
            let mut config = create_app_config(command_app("终端", "echo hi"), 0);
            config.work_dir = Some(temp.path().to_string_lossy().into_owned());

            let err = open_terminal_with_config(&config, |_| {
                Err(io::Error::new(io::ErrorKind::NotFound, "mock missing cmd"))
            })
            .expect_err("启动失败应走基础设施 Err");
            assert!(err.contains("打开命令行失败"), "{err}");
            assert!(err.contains("mock missing cmd"), "{err}");

            config.work_dir = Some(r"\\server\share".to_string());
            let result =
                open_terminal_with_config(&config, |_| panic!("UNC 路径不应调用 launcher"))
                    .unwrap();
            assert_eq!(result.code, -1);
            assert!(result.msg.contains("UNC"), "{}", result.msg);
        }

        #[test]
        fn terminal_flags_open_visible_console_without_detach_or_hide() {
            use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, DETACHED_PROCESS};
            let flags = terminal_creation_flags();
            assert_ne!(flags & CREATE_NEW_CONSOLE, 0);
            assert_ne!(flags & CREATE_UNICODE_ENVIRONMENT, 0);
            assert_eq!(flags & CREATE_NO_WINDOW, 0);
            assert_eq!(flags & DETACHED_PROCESS, 0);
        }
    }
}
