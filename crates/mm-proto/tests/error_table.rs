//! 码表文档与 `Code` 必须同步。
//!
//! `docs/design/errors.md` 是权威，`Code` 是它的 Rust 形状。任一侧先改了，这里立刻失败。

use mm_proto::ALL;

const DOC: &str = include_str!("../../../docs/design/errors.md");

/// 从反引号里取出所有看着像错误码的标记。
fn codes_in_doc() -> Vec<String> {
    DOC.split('`')
        .filter(|token| {
            let mut chars = token.chars();
            matches!(chars.next(), Some('E'))
                && token.len() > 2
                && chars.all(|c| c.is_ascii_uppercase() || c == '_')
        })
        .map(str::to_owned)
        .collect()
}

#[test]
fn every_code_appears_in_the_doc() {
    for code in ALL {
        assert!(
            DOC.contains(&format!("`{}`", code.as_str())),
            "{} 在 docs/design/errors.md 里没有条目",
            code.as_str()
        );
    }
}

#[test]
fn the_doc_lists_no_unknown_code() {
    for raw in codes_in_doc() {
        assert!(
            ALL.iter().any(|code| code.as_str() == raw),
            "docs/design/errors.md 出现未知码 {raw}"
        );
    }
}

#[test]
fn the_doc_lists_every_code_exactly_once_in_the_table() {
    // 表格行以 `| ` 开头并含反引号码；重复行说明文档里同一码写了两遍。
    let table_rows: Vec<&str> = DOC
        .lines()
        .filter(|line| line.starts_with("| `E"))
        .collect();
    assert_eq!(
        table_rows.len(),
        ALL.len(),
        "码表应有 {} 行，实际 {} 行",
        ALL.len(),
        table_rows.len()
    );
}
