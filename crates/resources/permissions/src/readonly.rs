//! # 命令准入:只读语义分类兼容视图（实现已收口到 [`crate::command_semantics`]）
//!
//! 保留 `zhuye_permissions::readonly::{AccessKind, classify_access}` 对外路径，
//! 唯一真实实现统一位于 [`crate::command_semantics`]。

pub use crate::command_semantics::{AccessKind, classify_access};

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(s: &str) -> Vec<String> {
        s.split_whitespace().map(|x| x.to_string()).collect()
    }

    fn kind(s: &str) -> AccessKind {
        classify_access(&argv(s))
    }

    #[test]
    fn stateful_git_and_gh_operations_are_not_readonly() {
        for command in [
            "git reflog expire --all",
            "git remote -v add origin example",
            "git branch --list --delete example",
            "gh api repos/example -f state=closed",
            "gh api repos/example --method=POST",
            "gh api repos/example -XPOST",
            "gh release download v1",
        ] {
            assert_ne!(kind(command), AccessKind::ReadOnly, "{command}");
        }
        assert_eq!(kind("git reflog show"), AccessKind::ReadOnly);
        assert_eq!(kind("gh api repos/example -X GET"), AccessKind::ReadOnly);
    }

    #[test]
    fn dynamic_or_writing_flags_are_never_auto_allowed() {
        for cmd in [
            "sed -i s/a/b/ file",
            "awk script file",
            "curl -o file http://127.0.0.1",
            "wget -O file http://127.0.0.1",
            "sort -ofile input",
            "sort --output=file input",
            "sort --compress-program=sh input",
            "find . -fprint output",
            "rg --pre=sh needle",
            "git -c core.pager=sh status",
            "git log --output=file",
            "yq -i script file",
            "xxd -r input output",
        ] {
            assert!(!kind(cmd).is_auto_allow(), "{cmd}");
        }
    }

    #[test]
    fn git_global_options_skipped_before_subcommand() {
        assert_eq!(kind("git -C /tmp/repo status"), AccessKind::ReadOnly);
        assert_eq!(kind("git --no-pager log"), AccessKind::ReadOnly);
        assert_eq!(kind("git -C /tmp/repo commit -m x"), AccessKind::Writes);
    }
}
