use crate::tr;

pub(super) fn after_restart() -> Option<&'static str> {
    let value = std::env::var("RCR_MACHINE_UPDATE_FAILURE").ok()?;
    let (status, code) = parse(&value)?;
    rcremote::warn2!("[update] restored_previous_version status={status} code={code}");
    Some(match (status, code) {
        (1, 1223) => tr!(
            "未完成 Windows 管理员确认，已保留原版本。",
            "Windows administrator approval was not completed. The previous version is still installed."
        ),
        (1, _) => tr!(
            "无法启动 Windows 安装程序，已保留原版本。",
            "Windows Setup could not start. The previous version is still installed."
        ),
        (2, _) => tr!(
            "安装程序提前退出，已保留原版本。",
            "Setup exited early. The previous version is still installed."
        ),
        (3, _) => tr!(
            "新版程序无法通过验证或启动，已恢复原版本。",
            "The new app could not be verified or started. The previous version was restored."
        ),
        (4, _) => tr!(
            "新版程序未通过启动检查，已恢复原版本。",
            "The new app did not pass its startup check. The previous version was restored."
        ),
        _ => tr!(
            "安装未能完成，已恢复原版本。",
            "Setup could not finish. The previous version was restored."
        ),
    })
}

fn parse(value: &str) -> Option<(u8, u32)> {
    let (status, code) = value.split_once(':')?;
    if !matches!(status.as_bytes(), [b'1'..=b'5'])
        || code.is_empty()
        || code.len() > 10
        || !code.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((status.parse().ok()?, code.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_known_stages_and_windows_error_codes() {
        assert_eq!(parse("1:1223"), Some((1, 1223)));
        assert_eq!(parse("5:4294967295"), Some((5, u32::MAX)));
        for invalid in ["0:0", "6:0", "1:-1", "1:4294967296", "1:0:0", "1:path"] {
            assert_eq!(parse(invalid), None);
        }
    }
}
