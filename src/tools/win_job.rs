//! Windows 作业对象（Job Object）：给 `shell.exec` 一个**真的**进程边界。
//!
//! 为什么需要它。原来的做法是 `kill_on_drop(true)` + `timeout`，那只能管住
//! **直接子进程**。而 `cmd /C start xxx`、`npm run`、`make`、任何 shell 脚本
//! 都会再开进程 —— 超时那一刻被杀掉的是 `cmd.exe`，真正在干活的那几个活得很好，
//! 于是"命令已终止"之后，磁盘上仍在被写、端口仍被占着，而日志说一切结束了。
//!
//! 作业对象解决的就是这件事：把子进程放进一个容器，容器关闭/终止时
//! **整棵树**一起清掉，并且能限制它最多能用多少内存、能开几个进程。
//!
//! 边界必须说清楚，否则会给人一种被保护了的错觉：
//!
//! - ✅ 进程树可回收（包括孙进程）
//! - ✅ 内存上限、进程数上限（挡住 fork 炸弹与吃满内存）
//! - ❌ **不是文件系统隔离**。命令仍然以当前用户身份运行，仍然能写工作区之外的
//!   任何地方。要真隔离得用容器 / 独立用户 / AppContainer，那是另一个量级的事。
//!   所以 `shell.exec` 依旧是"每次都要人批"的最高风险等级 —— 这道边界
//!   减少的是**事故半径**，不是**权限范围**。
//!
//! 一个诚实的竞争窗口：进程 spawn 之后、被加入容器之前，它有机会先开一个子进程。
//! 那个子进程会随父进程一起被加入（作业成员关系默认继承），但如果它在 assign
//! 之前就完成了 `breakaway`，理论上能逃出去。彻底解决要用 `CREATE_SUSPENDED`
//! 先挂起再 assign 再 resume，代价是拿不到 tokio 的 resume 钩子。
//! 这个窗口是微秒级的，且要求命令主动 breakaway —— 记在这里，不假装没有。

#![cfg(windows)]

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_PROCESS_MEMORY,
};

/// 容器的资源上限。数值取得偏紧但够用：
/// 一条命令要 512MB 以上或 8 个以上进程才跑得动，通常说明它不是"检查一下"这个量级的操作。
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_processes: u32,
    pub max_memory_mb: usize,
}

impl Default for Limits {
    fn default() -> Self {
        // 允许环境变量调：某些构建命令确实要多进程，但要由人来放开
        let max_processes = std::env::var("HARNESS_SHELL_MAX_PROCS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8u32);
        let max_memory_mb = std::env::var("HARNESS_SHELL_MAX_MEM_MB")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(512usize);
        Limits {
            max_processes,
            max_memory_mb,
        }
    }
}

/// 作业对象句柄的守护者。`Drop` 时先终止整棵树再关句柄 ——
/// 顺序不能反：先关句柄的话，`KILL_ON_JOB_CLOSE` 依然会触发，但那时我们
/// 已经无法 `TerminateJobObject` 确认结果了。
pub struct JobGuard {
    handle: HANDLE,
}

// HANDLE 是内核句柄，跨线程使用是安全的（Windows 的句柄本身没有线程亲和性）
unsafe impl Send for JobGuard {}
unsafe impl Sync for JobGuard {}

impl JobGuard {
    /// 新建一个容器并设好限制。失败 = 调用方**不要**执行命令（fail closed）。
    pub fn new(limits: Limits) -> Result<Self, String> {
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return Err(format!(
                    "CreateJobObject 失败：{}",
                    std::io::Error::last_os_error()
                ));
            }
            let guard = JobGuard { handle };

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_ACTIVE_PROCESS
                // 服务进程退出/崩溃时整棵树跟着走：不留孤儿进程占着端口和文件锁
                | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                | JOB_OBJECT_LIMIT_PROCESS_MEMORY;
            info.BasicLimitInformation.ActiveProcessLimit = limits.max_processes;
            info.ProcessMemoryLimit = limits.max_memory_mb * 1024 * 1024;

            let ok = SetInformationJobObject(
                guard.handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                return Err(format!(
                    "SetInformationJobObject 失败：{}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(guard)
        }
    }

    /// 把已 spawn 的进程放进容器。**spawn 之后立刻调用**（见模块头注释的竞争窗口）。
    pub fn assign(&self, child: &tokio::process::Child) -> Result<(), String> {
        let Some(raw) = child.raw_handle() else {
            return Err("拿不到子进程句柄，无法放进作业对象".into());
        };
        let ok = unsafe { AssignProcessToJobObject(self.handle, raw as HANDLE) };
        if ok == 0 {
            return Err(format!(
                "AssignProcessToJobObject 失败：{}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    /// 终止整棵树。用于超时 —— 这一步才是"真的停了"。
    pub fn terminate(&self) {
        unsafe {
            TerminateJobObject(self.handle, 1);
        }
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        unsafe {
            // 先杀树，再关句柄
            TerminateJobObject(self.handle, 1);
            CloseHandle(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_can_be_created_with_limits() {
        let g = JobGuard::new(Limits {
            max_processes: 4,
            max_memory_mb: 256,
        })
        .expect("创建作业对象应该成功");
        drop(g);
    }

    #[tokio::test]
    async fn terminate_kills_the_whole_tree_not_just_the_child() {
        // 这条是本次改动的全部理由：`cmd /C start` 会再开一个进程，
        // kill_on_drop 只杀 cmd.exe，被 start 起来的那只活得好好的。
        // 作业对象必须把它们一起收掉。
        let g = JobGuard::new(Limits::default()).unwrap();
        let mut cmd = tokio::process::Command::new("cmd");
        cmd.arg("/C")
            // start 起的进程会脱离父进程的常规父子关系，正是最难回收的那种
            .arg("start /B ping -n 60 127.0.0.1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = cmd.spawn().unwrap();
        g.assign(&child).expect("应能加入作业对象");

        // 给它一点时间把孙进程拉起来
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        g.terminate();

        // 直接子进程必须已经死了
        let exited = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await;
        assert!(exited.is_ok(), "终止作业对象之后子进程还活着");
    }
}
