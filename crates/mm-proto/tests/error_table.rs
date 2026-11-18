//! 码表文档与 `Code` 必须同步。
//!
//! `docs/design/errors.md` 是权威，`Code` 是它的 Rust 形状。任一侧先改了，这里立刻失败。
//! 只校验 §2 码表：§6 故意列出不许新增的码，不属于码表。

use mm_proto::ALL;

const DOC: &str = include_str!("../../../docs/design/errors.md");

/// §2 码表那一节。从 `## 2.` 到下一个 `## `。
fn code_table_section() -> &'static str {
    let start = DOC.find("## 2. 码表").expect("errors.md 缺 §2 码表");
    let rest = &DOC[start..];
    let end = rest[3..]
        .find("\n## ")
        .map(|offset| offset + 3)
        .unwrap_or(rest.len());
    &rest[..end]
}

/// 反引号里看着像错误码的标记。
fn codes_in(text: &str) -> Vec<String> {
    text.split('`')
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
fn every_code_has_a_row_in_the_table() {
    let table = code_table_section();
    for code in ALL {
        let needle = format!("| `{}` |", code.as_str());
        assert!(
            table.contains(&needle),
            "{} 在 errors.md §2 里没有表格行",
            code.as_str()
        );
    }
}

#[test]
fn the_table_lists_no_unknown_code() {
    for raw in codes_in(code_table_section()) {
        assert!(
            ALL.iter().any(|code| code.as_str() == raw),
            "errors.md §2 出现未知码 {raw}"
        );
    }
}

#[test]
fn the_table_has_one_row_per_code() {
    let rows = code_table_section()
        .lines()
        .filter(|line| line.starts_with("| `E"))
        .count();
    assert_eq!(
        rows,
        ALL.len(),
        "§2 码表应有 {} 行，实际 {rows} 行",
        ALL.len()
    );
}

#[test]
fn forbidden_codes_are_not_in_the_code_enum() {
    // §6 列出"不许新增的码"。它们必须真的不在 Code 里，否则规则与实现矛盾。
    let forbidden = DOC
        .split("## 6. 不许新增的码")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("errors.md 缺 §6");
    // 只取表格第一列的码；最后一列是"用什么替代"，那里出现的码必须存在。
    let first_column: Vec<&str> = forbidden
        .lines()
        .filter(|line| line.starts_with("| `E"))
        .filter_map(|line| line.trim_start_matches("| ").split(" |").next())
        .collect();

    for raw in codes_in(&first_column.join(" ")) {
        assert!(
            !ALL.iter().any(|code| code.as_str() == raw),
            "{raw} 已被列为不许新增，却在 Code 里"
        );
    }
}
