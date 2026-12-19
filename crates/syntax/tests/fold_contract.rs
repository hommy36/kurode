use std::path::PathBuf;
use std::time::{Duration, Instant};

use kurode_core::Document;
use kurode_syntax::{
    FoldRange, SyncOutcome, SyntaxLanguage, SyntaxState, compute_fold_ranges,
    spawn_background_parse,
};
use tokio::sync::mpsc;

fn range(start_line: usize, end_line: usize) -> FoldRange {
    FoldRange {
        start_line,
        end_line,
    }
}

fn assert_contains(language: SyntaxLanguage, source: &str, expected: FoldRange) {
    let ranges = compute_fold_ranges(language, source);
    assert!(
        ranges.contains(&expected),
        "{language:?} should contain {expected:?}, got {ranges:?}"
    );
    assert!(
        ranges
            .iter()
            .all(|range| range.is_valid() && range.end_line < source.split('\n').count()),
        "{language:?} returned an out-of-bounds range: {ranges:?}"
    );
}

#[test]
fn fold_range_reports_hidden_line_count() {
    assert_eq!(range(2, 5).line_count(), 3);
    assert!(!range(2, 2).is_valid());
}

#[test]
fn folds_rust_items_blocks_macros_imports_and_comments() {
    let source = r#"// heading
// details
use std::{
    fmt,
};

mod outer {
    impl Thing {
        fn run(&mut self, flag: bool) {
            if flag {
                while false {
                    loop {}
                }
            } else {
                for _ in 0..2 {}
            }
            match self {
                _ => {}
            }
        }
    }

    struct Example {
        value: usize,
    }

    enum Choice {
        One,
        Two,
    }

    union Bits {
        value: u32,
    }

    trait Run {
        fn run(&self);
    }
}

multiline!(
    one,
    two
);
"#;
    for expected in [
        range(0, 1),
        range(2, 4),
        range(6, 38),
        range(7, 20),
        range(8, 19),
        range(9, 15),
        range(10, 12),
        range(13, 15),
        range(16, 18),
        range(22, 24),
        range(26, 29),
        range(31, 33),
        range(35, 37),
        range(40, 43),
    ] {
        assert_contains(SyntaxLanguage::Rust, source, expected);
    }
}

#[test]
fn folds_python_compound_statements_and_containers() {
    let source = r#"class Example:
    def method(self, values):
        if values:
            for value in values:
                while value:
                    break
        elif values is None:
            pass
        else:
            with open("x") as stream:
                try:
                    match values:
                        case []:
                            pass
                except ValueError:
                    pass
                finally:
                    pass
        return [
            value
            for value in values
        ]

result = dict(
    first=1,
    second=2,
)
call(
    result,
)
"#;
    for expected in [
        range(0, 21),
        range(1, 21),
        range(2, 17),
        range(3, 5),
        range(4, 5),
        range(6, 7),
        range(8, 17),
        range(9, 17),
        range(10, 17),
        range(11, 13),
        range(12, 13),
        range(14, 15),
        range(16, 17),
        range(18, 21),
        range(23, 26),
        range(27, 29),
    ] {
        assert_contains(SyntaxLanguage::Python, source, expected);
    }
}

#[test]
fn folds_typescript_tsx_javascript_and_jsx_constructs() {
    let typescript = r#"import {
    Alpha,
    Beta,
} from "./types";

interface Shape {
    name: string;
}

type Dictionary = {
    [key: string]: number;
};

class Example {
    method(flag: boolean) {
        if (flag) {
            for (const value of []) {
                while (false) {}
            }
        }
        switch (flag) {
            case true:
                break;
        }
    }
}

function make() {
    return {
        values: [
            1,
            2,
        ],
    };
}

const arrow = () => {
    return make();
};
"#;
    for language in [SyntaxLanguage::TypeScript, SyntaxLanguage::Tsx] {
        for expected in [
            range(0, 3),
            range(5, 7),
            range(9, 11),
            range(13, 25),
            range(14, 24),
            range(15, 19),
            range(16, 18),
            range(20, 23),
            range(21, 22),
            range(27, 34),
            range(28, 33),
            range(29, 32),
            range(36, 38),
        ] {
            assert_contains(language, typescript, expected);
        }
    }

    let javascript = r#"import {
    Alpha,
} from "./types";
class Example {
    method() {
        const arrow = () => {
            return [
                1,
                2,
            ];
        };
    }
}
"#;
    for language in [SyntaxLanguage::JavaScript, SyntaxLanguage::Jsx] {
        for expected in [
            range(0, 2),
            range(3, 12),
            range(4, 11),
            range(5, 10),
            range(6, 9),
        ] {
            assert_contains(language, javascript, expected);
        }
    }
}

#[test]
fn folds_c_and_cpp_definitions_blocks_and_initializers() {
    let c = r#"struct Point {
    int x;
    int y;
};

enum Kind {
    One,
    Two,
};

int classify(int value) {
    if (value) {
        for (int i = 0; i < value; i++) {
            while (false) {}
        }
    }
    switch (value) {
        case 1:
            break;
    }
    int values[] = {
        1,
        2,
    };
    return value;
}
"#;
    for expected in [
        range(0, 3),
        range(5, 8),
        range(10, 25),
        range(11, 15),
        range(12, 14),
        range(16, 19),
        range(20, 23),
    ] {
        assert_contains(SyntaxLanguage::C, c, expected);
    }

    let cpp = r#"namespace demo {
class Example {
public:
    int method() {
        return 1;
    }
};
}
"#;
    for expected in [range(0, 7), range(1, 6), range(3, 5)] {
        assert_contains(SyntaxLanguage::Cpp, cpp, expected);
    }
}

#[test]
fn folds_json_objects_and_arrays() {
    let source = r#"{
    "array": [
        {
            "value": 1
        }
    ]
}"#;
    for expected in [range(0, 6), range(1, 5), range(2, 4)] {
        assert_contains(SyntaxLanguage::Json, source, expected);
    }
}

#[test]
fn folds_toml_tables_arrays_and_inline_tables() {
    let source = r#"[owner]
name = "Tom"
address = { city = "Paris" }
values = [
    1,
    2,
]
inline = {
    key = "value",
    other = 2,
}

[[products]]
name = "Hammer"

[[products]]
name = "Nail"
"#;
    for expected in [range(3, 6), range(7, 10), range(12, 13), range(15, 16)] {
        assert_contains(SyntaxLanguage::Toml, source, expected);
    }
}

#[test]
fn folds_markdown_atx_sections_setext_sections_fences_and_utf8() {
    let source = "# 标题\n\n正文\n\n## 小节\n内容\n\n```rust\nfn main() {}\n```\n\n## 下一节\n文本\n\n# 第二章\n正文\n\n结尾\n===\n之后\n";
    let ranges = compute_fold_ranges(SyntaxLanguage::Markdown, source);
    for expected in [
        range(0, 13),
        range(4, 10),
        range(7, 9),
        range(11, 13),
        range(14, 19),
    ] {
        assert!(
            ranges.contains(&expected),
            "Markdown should contain {expected:?}, got {ranges:?}"
        );
    }
    assert!(
        !ranges.contains(&range(16, 19)),
        "setext heading content must not be split by the preceding section: {ranges:?}"
    );
}

#[test]
fn fold_boundaries_crlf_malformed_empty_and_deep_nesting_are_safe() {
    for source in ["", "fn main() {}", "\n", "\r\n", "fn main() {\r\n}\r\n"] {
        let ranges = std::panic::catch_unwind(|| compute_fold_ranges(SyntaxLanguage::Rust, source))
            .expect("fold computation must not panic");
        if source.contains("{\r\n") {
            assert_eq!(ranges, vec![range(0, 1)]);
        } else {
            assert!(ranges.is_empty(), "{source:?} produced {ranges:?}");
        }
    }

    let malformed = "fn main() {\n    if {\n";
    let malformed_ranges =
        std::panic::catch_unwind(|| compute_fold_ranges(SyntaxLanguage::Rust, malformed))
            .expect("malformed input must not panic");
    let line_count = malformed.split('\n').count();
    assert!(
        malformed_ranges
            .iter()
            .all(|range| range.is_valid() && range.end_line < line_count)
    );
    assert!(compute_fold_ranges(SyntaxLanguage::PlainText, "a\nb\n").is_empty());

    let nested = format!("{}value{}", "[".repeat(300), "]".repeat(300));
    let ranges = std::panic::catch_unwind(|| compute_fold_ranges(SyntaxLanguage::Json, &nested))
        .expect("deep nesting must not panic");
    assert!(ranges.is_empty());
}

#[test]
fn fold_ranges_are_sorted_deduplicated_and_keep_outermost_per_start() {
    let source = "fn main() {\n    if true {\n        println!(\"x\");\n    }\n}\n";
    let first = compute_fold_ranges(SyntaxLanguage::Rust, source);
    let second = compute_fold_ranges(SyntaxLanguage::Rust, source);
    assert_eq!(first, second);
    assert!(first.windows(2).all(|pair| {
        pair[0].start_line < pair[1].start_line
            || (pair[0].start_line == pair[1].start_line && pair[0].end_line <= pair[1].end_line)
    }));
    assert_eq!(
        first.iter().filter(|range| range.start_line == 0).count(),
        1
    );
    assert!(first.contains(&range(0, 4)));
    assert!(first.contains(&range(1, 3)));
}

#[test]
fn syntax_state_updates_folds_after_incremental_text_and_document_edits() {
    let source = "fn main() {\n    let value = 1;\n}\n";
    let mut state = SyntaxState::from_text(SyntaxLanguage::Rust, source);
    assert_eq!(state.fold_ranges(), &[range(0, 2)]);

    let inserted = "fn main() {\n    let value = 1;\n    // inserted\n}\n";
    assert!(state.sync_text(inserted));
    assert_eq!(state.fold_ranges(), &[range(0, 3)]);

    let joined = "fn main() { let value = 1; }\n";
    assert!(state.sync_text(joined));
    assert!(state.fold_ranges().is_empty());
    assert!(!state.sync_text(joined));

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("main.rs");
    std::fs::write(&path, source).unwrap();
    let mut document = Document::open(&path).unwrap();
    let mut state = SyntaxState::new(SyntaxLanguage::Rust);
    assert_eq!(state.sync_document(&document), SyncOutcome::Ready);
    assert_eq!(state.fold_ranges(), &[range(0, 2)]);
    document.buffer_mut().move_document_end(false);
    document.buffer_mut().insert_text("// document edit\n");
    assert_eq!(state.sync_document(&document), SyncOutcome::Ready);
    assert_eq!(state.fold_ranges(), &[range(0, 2)]);
    assert!(state.incremental_updates() >= 1);
}

#[test]
fn background_parse_installs_folds_and_failure_clears_them() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let source = "fn main() {\n    let value = 1;\n}\n";
    spawn_background_parse(
        PathBuf::from("main.rs"),
        SyntaxLanguage::Rust,
        7,
        source.to_owned(),
        tx,
    );
    let result = receive_with_timeout(&mut rx);
    assert_eq!(result.fold_ranges(), vec![range(0, 2)]);

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("big.rs");
    let source = source.repeat(8000);
    std::fs::write(&path, &source).unwrap();
    let document = Document::open(&path).unwrap();
    let mut state = SyntaxState::new(SyntaxLanguage::Rust);
    let (state_id, text) = match state.sync_document(&document) {
        SyncOutcome::NeedsBackground { state_id, text } => (state_id, text),
        other => panic!("expected background parse, got {other:?}"),
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    spawn_background_parse(path.clone(), SyntaxLanguage::Rust, state_id, text, tx);
    let result = receive_with_timeout(&mut rx);
    assert!(state.install_background(&result));
    assert_eq!(state.fold_ranges().len(), 8000);
    assert_eq!(state.fold_ranges()[0], range(0, 2));
    assert_eq!(state.fold_ranges()[7999], range(23997, 23999));
    assert!(state.is_ready());
}

fn receive_with_timeout(
    rx: &mut mpsc::UnboundedReceiver<kurode_syntax::SyntaxParseResult>,
) -> kurode_syntax::SyntaxParseResult {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match rx.try_recv() {
            Ok(result) => return result,
            Err(mpsc::error::TryRecvError::Empty) => {
                assert!(Instant::now() < deadline, "background parse timed out");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("channel failed: {error}"),
        }
    }
}

#[test]
fn folds_rust_consecutive_line_comments_via_syntax_tree() {
    assert_contains(SyntaxLanguage::Rust, "// a\n// b", range(0, 1));
    assert_contains(SyntaxLanguage::Rust, "// a\n// b\n", range(0, 1));
    assert_contains(SyntaxLanguage::Rust, "// a\n// b\n// c\n", range(0, 2));
    assert!(
        !compute_fold_ranges(SyntaxLanguage::Rust, "// a\nfn f() {}\n// b\n")
            .contains(&range(0, 2)),
        "comments separated by code must not form one fold block"
    );
    assert!(
        compute_fold_ranges(SyntaxLanguage::Rust, "// only\n").is_empty(),
        "a single comment line must not fold"
    );

    let string_source = "let text = r#\"\n// not a comment\n// still not\n\"#;\n";
    let ranges = compute_fold_ranges(SyntaxLanguage::Rust, string_source);
    assert!(
        !ranges.contains(&range(1, 2)),
        "comment-like lines inside a raw string must not fold: {ranges:?}"
    );

    let mixed = "let text = r#\"\n// inside\n// inside2\n\"#;\n// real a\n// real b\n";
    let ranges = compute_fold_ranges(SyntaxLanguage::Rust, mixed);
    assert!(
        !ranges.contains(&range(1, 2)),
        "raw string content must not fold: {ranges:?}"
    );
    assert!(
        ranges.contains(&range(4, 5)),
        "real consecutive comments should fold: {ranges:?}"
    );
}

#[test]
fn invalidate_then_same_text_sync_restores_folds_and_clean_reload_keeps_them() {
    let source = "fn main() {\n    let value = 1;\n}\n";
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("main.rs");
    std::fs::write(&path, source).unwrap();
    let mut document = Document::open(&path).unwrap();

    let mut state = SyntaxState::new(SyntaxLanguage::Rust);
    assert_eq!(state.sync_document(&document), SyncOutcome::Ready);
    assert_eq!(state.fold_ranges(), &[range(0, 2)]);
    state.invalidate();
    assert!(state.fold_ranges().is_empty());
    // Same revision, same text after invalidate.
    assert_eq!(state.sync_document(&document), SyncOutcome::Ready);
    assert_eq!(state.fold_ranges(), &[range(0, 2)]);

    // Clean reload changes the revision while text content stays identical.
    document.buffer_mut().replace_text_clean(source);
    state.invalidate();
    assert_eq!(state.sync_document(&document), SyncOutcome::Ready);
    assert_eq!(state.fold_ranges(), &[range(0, 2)]);

    // Clean reload without explicit invalidation but same text.
    document.buffer_mut().replace_text_clean(source);
    assert_eq!(state.sync_document(&document), SyncOutcome::Ready);
    assert_eq!(state.fold_ranges(), &[range(0, 2)]);

    // Clean reload with different text updates folds.
    document
        .buffer_mut()
        .replace_text_clean("fn other() {\n    let x = 2;\n}\n");
    assert_eq!(state.sync_document(&document), SyncOutcome::Ready);
    assert_eq!(state.fold_ranges(), &[range(0, 2)]);

    // from_text state invalidated before the first document sync.
    document.buffer_mut().replace_text_clean(source);
    let mut from_text = SyntaxState::from_text(SyntaxLanguage::Rust, source);
    from_text.invalidate();
    assert_eq!(from_text.sync_document(&document), SyncOutcome::Ready);
    assert_eq!(from_text.fold_ranges(), &[range(0, 2)]);
}
