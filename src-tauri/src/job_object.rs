#[cfg(target_os = "windows")]
mod windows_impl {
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use std::sync::Mutex;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    pub struct JobObject {
        /// 内核句柄。为空表示创建失败：此时退化为不托管，
        /// 子进程不会随本程序退出而结束（显式「退出」时的 cleanup 仍会逐个收掉）
        handle: Mutex<HANDLE>,
    }

    impl JobObject {
        /// 创建 Job Object。失败不向上抛：它只负责「本程序退出时子进程随之结束」这层兜底，
        /// 拿不到时不该让整个程序在启动阶段 panic，由调用方记一条错误日志后继续运行
        pub fn new() -> Self {
            unsafe {
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                let mut usable = !handle.is_null();
                if usable
                    && SetInformationJobObject(
                        handle,
                        JobObjectExtendedLimitInformation,
                        &info as *const _ as *const _,
                        std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                    ) == 0
                {
                    CloseHandle(handle);
                    usable = false;
                }
                Self {
                    handle: Mutex::new(if usable { handle } else { std::ptr::null_mut() }),
                }
            }
        }

        /// Job Object 是否创建成功
        pub fn is_available(&self) -> bool {
            !self.handle.lock().unwrap().is_null()
        }

        pub fn assign_process(&self, child: &mut Child) -> Result<(), String> {
            unsafe {
                let job = *self.handle.lock().unwrap();
                if job.is_null() {
                    return Err("Job Object 不可用".to_string());
                }
                let proc = child.as_raw_handle() as HANDLE;
                if proc.is_null() {
                    return Err(format!("invalid handle for pid {}", child.id()));
                }
                if AssignProcessToJobObject(job, proc) == 0 {
                    return Err(format!(
                        "AssignProcessToJobObject failed for pid {}",
                        child.id()
                    ));
                }
                Ok(())
            }
        }

        /// 把一棵已经存在的进程树里不在 Job 中的进程补登记进去，返回这次新登记的进程数。
        ///
        /// [`Self::assign_process`] 只登记传入的那个进程本身，此后它派生的子进程才会自动继承；
        /// 在此之前已经创建出来的进程不会被追溯。包装进程 `cmd.exe` 从创建到被登记之间的
        /// 几十毫秒里，第一批子进程（真正干活的 node / java）可能已经出来了——只登记包装进程的话，
        /// 本程序异常退出时随之结束的只有 cmd.exe，应用本身留在后台。
        ///
        /// 逐个检查、缺哪个补哪个，重复调用没有副作用；已经退出或无权打开的进程跳过，不算失败
        pub fn adopt_tree(&self, pids: &[u32]) -> usize {
            use windows_sys::Win32::System::JobObjects::IsProcessInJob;
            use windows_sys::Win32::System::Threading::{
                OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA,
                PROCESS_TERMINATE,
            };

            let job = *self.handle.lock().unwrap();
            if job.is_null() {
                return 0;
            }
            let mut adopted = 0;
            // SAFETY: job 是本结构体持有、未关闭的句柄；每个进程句柄由 OpenProcess 取得、
            // 用完立即 CloseHandle；IsProcessInJob 的出参指向有效的本地变量
            unsafe {
                for &pid in pids {
                    // AssignProcessToJobObject 要求 SET_QUOTA 与 TERMINATE，IsProcessInJob 要求查询权限
                    let handle = OpenProcess(
                        PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                        0,
                        pid,
                    );
                    if handle.is_null() {
                        continue;
                    }
                    let mut in_job: windows_sys::core::BOOL = 0;
                    let already = IsProcessInJob(handle, job, &mut in_job) != 0 && in_job != 0;
                    if !already && AssignProcessToJobObject(job, handle) != 0 {
                        adopted += 1;
                    }
                    CloseHandle(handle);
                }
            }
            adopted
        }
    }

    impl Drop for JobObject {
        fn drop(&mut self) {
            unsafe {
                let h = *self.handle.lock().unwrap();
                if !h.is_null() {
                    CloseHandle(h);
                }
            }
        }
    }

    // SAFETY: 结构体内只有一个由 Mutex 保护的 Windows 内核句柄。
    // 句柄本身是进程级的不透明值，跨线程传递与共享访问都由 Mutex 串行化，
    // 且 Drop 时才会 CloseHandle，因此 Send / Sync 是安全的。
    unsafe impl Send for JobObject {}
    unsafe impl Sync for JobObject {}
}

#[cfg(target_os = "windows")]
pub use windows_impl::JobObject;

#[cfg(not(target_os = "windows"))]
mod other_impl {
    pub struct JobObject;

    impl JobObject {
        /// 非 Windows 平台没有 Job Object，托管是空操作
        pub fn new() -> Self {
            Self
        }

        pub fn is_available(&self) -> bool {
            true
        }

        pub fn assign_process(&self, _child: &mut std::process::Child) -> Result<(), String> {
            Ok(())
        }

        /// 非 Windows 平台没有 Job Object，补登记是空操作
        pub fn adopt_tree(&self, _pids: &[u32]) -> usize {
            0
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub use other_impl::JobObject;
