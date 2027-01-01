use crate::secure_desktop::{self, ServiceStatus};
use crate::tr;
use std::cell::Cell;
use std::time::{Duration, Instant};

// Cache only the comparatively expensive Windows service and account checks.
// The live connection flags and locale are evaluated on every render.
thread_local! {
    static LAST: Cell<Option<(Instant, ServiceStatus, bool)>> = const { Cell::new(None) };
}

pub(super) fn status() -> &'static str {
    let (_, service, enrolled) = LAST.with(|last| {
        if let Some(sample) = last
            .get()
            .filter(|v| v.0.elapsed() < Duration::from_secs(1))
        {
            return sample;
        }
        let service = secure_desktop::service_status();
        let enrolled = service == ServiceStatus::Running && secure_desktop::enrolled_here();
        let sample = (Instant::now(), service, enrolled);
        last.set(Some(sample));
        sample
    });
    if service == ServiceStatus::Running && enrolled && secure_desktop::normal_input_ready() {
        return tr!(
            "已就绪，可控制管理员窗口",
            "Ready to control elevated windows"
        );
    }
    label(
        service,
        enrolled,
        secure_desktop::connected(),
        secure_desktop::secure_active(),
    )
}

fn label(service: ServiceStatus, enrolled: bool, connected: bool, active: bool) -> &'static str {
    match service {
        ServiceStatus::Unknown => tr!("无法读取服务状态", "Service status unavailable"),
        ServiceStatus::NotInstalled => tr!("服务未安装", "Service not installed"),
        ServiceStatus::Starting => tr!("服务正在启动", "Service starting"),
        ServiceStatus::Stopped => tr!("服务未运行", "Service stopped"),
        ServiceStatus::Running if !enrolled => tr!("无法确认账户登记", "Enrollment unverified"),
        ServiceStatus::Running if !connected => {
            tr!("服务运行中，尚未连接", "Service running, disconnected")
        }
        ServiceStatus::Running if active => tr!(
            "正在共享安全桌面（锁屏、登录或 UAC）",
            "Streaming secure desktop (lock screen, sign-in, or UAC)"
        ),
        ServiceStatus::Running => tr!("已连接", "Connected"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locale::{with_language, Language};

    #[test]
    fn running_service_is_not_a_connection() {
        with_language(Language::Chinese, || {
            for active in [false, true] {
                assert_eq!(
                    label(ServiceStatus::Running, true, false, active),
                    "服务运行中，尚未连接"
                );
            }
            assert_eq!(label(ServiceStatus::Running, true, true, false), "已连接");
        });
        with_language(Language::English, || {
            assert_eq!(
                label(ServiceStatus::Starting, true, true, true),
                "Service starting"
            );
            assert_eq!(
                label(ServiceStatus::Unknown, true, true, true),
                "Service status unavailable"
            );
            assert_eq!(
                label(ServiceStatus::Running, false, true, true),
                "Enrollment unverified"
            );
            assert_eq!(
                label(ServiceStatus::Running, true, false, true),
                "Service running, disconnected"
            );
        });
    }
}
