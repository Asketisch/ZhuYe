//! Bash 命令安全分类兼容视图 —— 实现已统一收口到 [`zhuye_permissions::command_semantics`]。
//!
//! 保留 `zhuye_hooks::bash_classify::{BashCommandClass, classify_command}` 与
//! `zhuye_hooks::{BashCommandClass, classify_command}` 路径兼容。

pub use zhuye_permissions::command_semantics::{BashCommandClass, classify_command};

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_protocol::RiskLevel;

    #[test]
    fn risk_level_mapping() {
        assert_eq!(BashCommandClass::Safe.risk_level(), RiskLevel::Low);
        assert_eq!(BashCommandClass::Dangerous.risk_level(), RiskLevel::High);
    }

    #[test]
    fn classify_dev_block_device_write_stays_dangerous() {
        assert_eq!(
            classify_command("dd if=/dev/zero of=/dev/sda"),
            BashCommandClass::Dangerous
        );
        assert_eq!(
            classify_command("echo foo > /dev/sda"),
            BashCommandClass::Dangerous
        );
        assert_eq!(
            classify_command("cat x > /dev/nvme0n1"),
            BashCommandClass::Dangerous
        );
        assert_eq!(
            classify_command("echo x 1>/dev/sda"),
            BashCommandClass::Dangerous
        );
    }

    #[test]
    fn classify_chain_with_substitution_stays_risky() {
        assert_eq!(
            classify_command("ls $(echo foo) && pwd"),
            BashCommandClass::Risky
        );
    }

    #[test]
    fn classify_image_inspection_chain_is_safe() {
        assert_eq!(
            classify_command(
                "file /Users/admin/Code/CNB/ZhuYe-Family/logo.png; \
                 identify /Users/admin/Code/CNB/ZhuYe-Family/logo.png 2>/dev/null \
                 || sips -g pixelWidth -g pixelHeight /Users/admin/Code/CNB/ZhuYe-Family/logo.png 2>&1"
            ),
            BashCommandClass::Safe
        );
        assert_eq!(
            classify_command("find . -name '*.png' | xargs identify"),
            BashCommandClass::Safe
        );
    }
}
