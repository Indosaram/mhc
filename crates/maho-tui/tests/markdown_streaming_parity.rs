//! Strict byte-for-byte parity tests comparing incremental streaming `Markdown::render(width)`
//! against one-shot `Markdown::render(width)` across chunk sizes and adversarial markdown edges.

use std::sync::Arc;

use maho_tui::components::markdown::{
    DefaultTextStyle, Markdown, MarkdownOptions, MarkdownTheme, ThemeFn,
};
use maho_tui::terminal_image::{TerminalCapabilities, with_capabilities};

fn wrap(open: &'static str, close: &'static str) -> ThemeFn {
    Arc::new(move |text: &str| format!("\u{1b}[{open}m{text}\u{1b}[{close}m"))
}

fn test_theme(with_highlight: bool) -> MarkdownTheme {
    let bold = wrap("1", "22");
    let dim = wrap("2", "22");
    let italic = wrap("3", "23");
    let underline = wrap("4", "24");
    let strikethrough = wrap("9", "29");
    let cyan = wrap("36", "39");
    let blue = wrap("34", "39");
    let yellow = wrap("33", "39");
    let green = wrap("32", "39");
    let magenta = wrap("35", "39");
    MarkdownTheme {
        id: if with_highlight { 42_002 } else { 42_001 },
        heading: {
            let (bold, cyan) = (bold.clone(), cyan.clone());
            Arc::new(move |text: &str| bold(&cyan(text)))
        },
        link: blue,
        link_url: dim.clone(),
        code: yellow,
        code_block: green,
        code_block_border: dim.clone(),
        quote: italic.clone(),
        quote_border: dim.clone(),
        hr: dim,
        list_bullet: cyan,
        bold,
        italic,
        strikethrough,
        underline,
        strong: None,
        emphasis: None,
        deleted: None,
        highlight_code: with_highlight.then(|| {
            let magenta = magenta.clone();
            Arc::new(move |code: &str, lang: Option<&str>| {
                let tag = lang.unwrap_or("plain");
                code.split('\n')
                    .map(|line| {
                        if line.contains("fn ") || line.contains("const ") || line.contains('"') {
                            format!("[{tag}]{}", magenta(line))
                        } else {
                            line.to_owned()
                        }
                    })
                    .collect()
            }) as maho_tui::components::markdown::HighlightFn
        }),
        code_block_indent: None,
    }
}

fn chunk_boundaries(text: &str, chunk_bytes: usize) -> Vec<usize> {
    if chunk_bytes == 1 {
        return text
            .char_indices()
            .map(|(idx, _)| idx)
            .skip(1)
            .chain(std::iter::once(text.len()))
            .collect();
    }
    let mut ends = Vec::new();
    let mut pos = 0usize;
    while pos < text.len() {
        let mut next = (pos + chunk_bytes).min(text.len());
        while next < text.len() && !text.is_char_boundary(next) {
            next += 1;
        }
        pos = next;
        ends.push(pos);
    }
    ends
}

#[allow(clippy::too_many_arguments)]
fn assert_streaming_parity(
    name: &str,
    doc: &str,
    chunk_sizes: &[usize],
    width: usize,
    padding_x: usize,
    padding_y: usize,
    style: Option<DefaultTextStyle>,
    with_highlight: bool,
) {
    for &chunk_size in chunk_sizes {
        let mut streaming = Markdown::new(
            "",
            padding_x,
            padding_y,
            test_theme(with_highlight),
            style.clone(),
            MarkdownOptions::default(),
        );
        streaming.set_streaming(true);

        for end in chunk_boundaries(doc, chunk_size) {
            let prefix = &doc[..end];
            streaming.set_text(prefix);
            let actual = streaming.render(width);

            let mut oneshot = Markdown::new(
                prefix,
                padding_x,
                padding_y,
                test_theme(with_highlight),
                style.clone(),
                MarkdownOptions::default(),
            );
            let expected = oneshot.render(width);

            assert_eq!(
                actual, expected,
                "{name}: mismatch at chunk_size={chunk_size}, prefix_bytes={end}, width={width}"
            );
        }
    }
}

const COMPREHENSIVE_DOC: &str = r#"# Top Heading

Intro paragraph with **bold**, *italic*, `codespan`, and a late link [ref-one][late1].

Setext Level 1
==============

Setext Level 2
--------------

## Lists (Tight and Loose)

- tight item 1
  - nested tight A
  - nested tight B
- tight item 2

1. loose item 1

2. loose item 2

   Continuation paragraph inside loose item 2.

3. loose item 3

## Table & Blockquote

| Name | Value | Notes |
| --- | --- | --- |
| Alpha | 100 | 한글 테스트 🚀 |
| Beta | 200 | 日本語テスト ✨ |

> Quoted heading
>
> - quoted list item 1
> - quoted list item 2
>
> ```rust
> let inside_quote = 42;
> ```

## Code Blocks

```rust
fn main() {
    let x = 1;
    /* multi-line
       comment */
    println!("{x}");
}
```

```ts
const greeting: string = "hello world";
console.log(greeting);
```

```json
{
  "key": "value",
  "emoji": "🔥🎉",
  "cjk": "한국어"
}
```

~~~
tilde fenced block
line 2
~~~

Final paragraph referencing [second link][late2] and [first link][late1].

[late1]: https://example.com/first "First"
[late2]: https://example.com/second
"#;

#[test]
fn streaming_parity_comprehensive_all_chunk_sizes() {
    with_capabilities(TerminalCapabilities::default(), || {
        assert_streaming_parity(
            "comprehensive_no_bg",
            COMPREHENSIVE_DOC,
            &[1, 7, 64, 500],
            80,
            1,
            1,
            None,
            true,
        );
    });
}

#[test]
fn streaming_parity_with_background_and_padding() {
    with_capabilities(TerminalCapabilities::default(), || {
        let style = DefaultTextStyle {
            color: Some(wrap("37", "39")),
            bg_color: Some(wrap("40", "49")),
            ..Default::default()
        };
        assert_streaming_parity(
            "comprehensive_with_bg",
            COMPREHENSIVE_DOC,
            &[7, 64, 500],
            60,
            2,
            1,
            Some(style),
            true,
        );
    });
}

#[test]
fn streaming_parity_crlf_and_tabs_split_at_every_char() {
    with_capabilities(TerminalCapabilities::default(), || {
        let doc = "# Heading\r\n\r\nPara\twith\ttabs.\r\n\r\n- item 1\r\n\r\n- item 2\r\n\r\n```rust\r\n\tlet x = 1;\r\n\tlet y = 2;\r\n```\r\n";
        assert_streaming_parity("crlf_tabs", doc, &[1, 7, 64], 72, 1, 0, None, true);
    });
}

#[test]
fn streaming_parity_late_link_def_after_many_committed_blocks() {
    with_capabilities(TerminalCapabilities::default(), || {
        let mut doc = String::from("Lead paragraph with [target][late].\n\n");
        for i in 0..8 {
            doc.push_str(&format!(
                "### Block {i}\n\nBody paragraph {i} mentioning [target][late].\n\n"
            ));
        }
        doc.push_str("[late]: https://example.com/late-definition\n");
        assert_streaming_parity(
            "late_link_def",
            &doc,
            &[1, 7, 64, 500],
            80,
            1,
            0,
            None,
            false,
        );
    });
}

#[test]
fn streaming_parity_loose_list_continuation_and_indented_code() {
    with_capabilities(TerminalCapabilities::default(), || {
        let doc = "- first\n\n- second\n\n- third\n\n    indented line 1\n\n    indented line 2\n\nAfter.\n";
        assert_streaming_parity(
            "loose_list_and_indented_code",
            doc,
            &[1, 7, 64],
            80,
            0,
            0,
            None,
            false,
        );
    });
}

#[test]
fn streaming_parity_width_resizes_mid_stream() {
    with_capabilities(TerminalCapabilities::default(), || {
        let widths = [80usize, 40, 120, 30, 80];
        let mut streaming =
            Markdown::new("", 1, 0, test_theme(true), None, MarkdownOptions::default());
        streaming.set_streaming(true);

        for (step, end) in chunk_boundaries(COMPREHENSIVE_DOC, 37)
            .into_iter()
            .enumerate()
        {
            let width = widths[step % widths.len()];
            let prefix = &COMPREHENSIVE_DOC[..end];
            streaming.set_text(prefix);
            let actual = streaming.render(width);

            let mut oneshot = Markdown::new(
                prefix,
                1,
                0,
                test_theme(true),
                None,
                MarkdownOptions::default(),
            );
            let expected = oneshot.render(width);
            assert_eq!(
                actual, expected,
                "width resize step={step} width={width} end={end}"
            );
        }
    });
}

#[test]
fn streaming_parity_truncated_interrupted_and_non_append_mutations() {
    with_capabilities(TerminalCapabilities::default(), || {
        let mut streaming =
            Markdown::new("", 1, 1, test_theme(true), None, MarkdownOptions::default());
        streaming.set_streaming(true);

        let sequence = [
            "# Title\n\nFirst para.\n\nSecond para.\n\n```rust\nlet a = 1;\nlet b = 2;\n",
            "# Title\n\nFirst para.\n\nSecond para.\n\n```rust\nlet a = 1;\nlet b = 2;\nlet c = 3;\n```",
            // Truncated / interrupted stream:
            "# Title\n\nFirst para.",
            // Non-append mutation of same length:
            "# Other\n\nFirst para.",
            // Empty reset:
            "   ",
            // Fresh stream after reset:
            "## Restart\n\n- a\n- b\n\nDone.",
        ];

        for (idx, text) in sequence.iter().enumerate() {
            streaming.set_text(text);
            let actual = streaming.render(80);

            let mut oneshot = Markdown::new(
                text,
                1,
                1,
                test_theme(true),
                None,
                MarkdownOptions::default(),
            );
            let expected = oneshot.render(80);
            assert_eq!(actual, expected, "mutation step {idx}");
        }

        // Toggle streaming off and verify final cached render parity.
        streaming.set_streaming(false);
        let final_text = "## Restart\n\n- a\n- b\n\nDone.\n\nFinalized.";
        streaming.set_text(final_text);
        let actual = streaming.render(80);
        let mut oneshot = Markdown::new(
            final_text,
            1,
            1,
            test_theme(true),
            None,
            MarkdownOptions::default(),
        );
        assert_eq!(actual, oneshot.render(80));
    });
}

#[test]
fn streaming_parity_unclosed_block_math_spanning_blank_lines() {
    with_capabilities(TerminalCapabilities::default(), || {
        let doc = "Intro para.\n\n$$\nx = 1\n\ny = 2\n\nz = x + y\n$$\n\nMiddle.\n\n\\[\na^2 + b^2\n\n= c^2\n\\]\n\nOutro.\n";
        assert_streaming_parity(
            "block_math_blank_lines",
            doc,
            &[1, 5, 17, 64],
            80,
            1,
            0,
            None,
            false,
        );
    });
}

#[test]
fn streaming_parity_multiline_case_insensitive_and_duplicate_link_defs() {
    with_capabilities(TerminalCapabilities::default(), || {
        // Case-insensitive late definition after committed blocks + multi-line title spanning
        // blank lines + duplicate definition followed by a single newline.
        let doc = concat!(
            "First [target][foo] and [second][bar] and [dup link][dup].\n\n",
            "[dup]: https://example.com/first\n\n",
            "Paragraph 1.\n\n",
            "Paragraph 2.\n\n",
            "[DUP]: https://example.com/second-ignored\n",
            "Paragraph right after duplicate def with single newline.\n\n",
            "[FOO]: https://example.com/upper-case\n",
            "\"Title on next line\"\n\n",
            "[bar]: https://example.com/multiline \"title line 1\n\n",
            "title line 2\"\n\n",
            "Closing paragraph.\n"
        );
        assert_streaming_parity(
            "multiline_case_dup_defs",
            doc,
            &[1, 4, 13, 64],
            80,
            1,
            0,
            None,
            false,
        );
    });
}

#[test]
fn streaming_parity_setext_tables_lazy_blockquotes_and_list_transitions() {
    with_capabilities(TerminalCapabilities::default(), || {
        let doc = concat!(
            "Block 0.\n\n",
            "Setext line 1\nSetext line 2\n===\n\n",
            "Subheading line\n---\n\n",
            "| Col A | Col B | Col C |\n",
            "| :--- | :---: | ---: |\n",
            "| 1 | 2 | 3 |\n",
            "| 4 | 5 | 6 |\n\n",
            "> quote line 1\n",
            "lazy continuation line 2\n",
            "> > nested quote\n",
            "lazy nested continuation\n\n",
            "1. ordered tight 1\n\n",
            "2. ordered becomes loose 2\n\n",
            "    indented code 1\n\n",
            "    indented code 2\n\n",
            "Trailing spaces   \nNext line.\n"
        );
        assert_streaming_parity(
            "setext_tables_quotes_lists",
            doc,
            &[1, 3, 11, 37],
            76,
            1,
            1,
            None,
            true,
        );
    });
}

#[test]
fn streaming_parity_large_stream_bounded_cache_and_reset() {
    with_capabilities(TerminalCapabilities::default(), || {
        let mut doc = String::with_capacity(120_000);
        for i in 0..400 {
            doc.push_str(&format!(
                "## Section {i}\n\nParagraph {i} with **bold**, `code_{i}`, and [link](https://example.com/{i}).\n\n"
            ));
        }

        let mut streaming =
            Markdown::new("", 1, 0, test_theme(true), None, MarkdownOptions::default());
        streaming.set_streaming(true);

        // Stream in 2 KiB chunks across >100 KiB total.
        for end in chunk_boundaries(&doc, 2048) {
            streaming.set_text(&doc[..end]);
            let _ = streaming.render(80);
        }
        let actual = streaming.render(80);
        let mut oneshot = Markdown::new(
            &doc,
            1,
            0,
            test_theme(true),
            None,
            MarkdownOptions::default(),
        );
        assert_eq!(actual, oneshot.render(80));

        // Reset via set_streaming(false) and re-stream a fresh small doc.
        streaming.set_streaming(false);
        streaming.set_streaming(true);
        let small = "# Fresh\n\nAfter reset.\n";
        streaming.set_text(small);
        let actual_small = streaming.render(80);
        let mut oneshot_small = Markdown::new(
            small,
            1,
            0,
            test_theme(true),
            None,
            MarkdownOptions::default(),
        );
        assert_eq!(actual_small, oneshot_small.render(80));
    });
}

#[test]
fn streaming_parity_randomized_chunk_fuzz_55_tricky_documents() {
    with_capabilities(TerminalCapabilities::default(), || {
        let docs: Vec<String> = vec![
            "# H1\n\nPara\n===\n".into(),
            "Para\n---\n\nNext\n".into(),
            "A\nB\n---\n\nC\nD\n===\n".into(),
            "| a | b |\n| - | - |\n| 1 | 2 |\n".into(),
            "Intro\n| a | b |\n| --- | --- |\n| x | y |\n".into(),
            "> line 1\nlazy 2\n> line 3\n".into(),
            "> > deep\nlazy deep\n\n> shallow\n".into(),
            "- a\n- b\n\n- c\n".into(),
            "- a\n\n  nested para\n\n- b\n".into(),
            "1. one\n\n2. two\n\n3. three\n".into(),
            "1. one\n\n10. ten\n".into(),
            "- [ ] todo\n- [x] done\n\n- [ ] loose\n".into(),
            "    code 1\n    code 2\n\n    code 3\n".into(),
            "Para\n    indented continuation\n\n    real code\n".into(),
            "```rust\nlet x = 1;\n```\n".into(),
            "```rust\nfn f() {\n    let\n\n    y = 2;\n}\n```\n".into(),
            "~~~\ntilde 1\n~~\ntilde 2\n~~~\n".into(),
            "````md\n```rust\nlet x = 1;\n```\n````\n".into(),
            "$$\na + b\n\nc + d\n$$\n".into(),
            "\\[\nx = 1\n\ny = 2\n\\]\n".into(),
            "$$\nunclosed math\n\nwith `backtick` cancels\n\nnext\n".into(),
            "[a][ref]\n\nP1\n\nP2\n\n[ref]: https://example.com\n".into(),
            "[a][Ref]\n\nP1\n\nP2\n\n[REF]: https://example.com/case\n".into(),
            "[a][m]\n\nP1\n\n[m]: https://example.com \"line 1\n\nline 2\"\n".into(),
            "[d][x]\n\n[x]: https://one\n\nP1\n\n[X]: https://two\nP2\n".into(),
            "[Note] not a def\n\nPara 2\n\nPara 3\n".into(),
            "[link](https://example.com) inline\n\nPara 2\n\nPara 3\n".into(),
            "<div>\nhello\n</div>\n\nPara\n".into(),
            "<pre>\nline 1\n\nline 2\n</pre>\n\nAfter\n".into(),
            "<!-- comment\n\nstill comment -->\n\nAfter\n".into(),
            "---\n\n***\n\n___\n".into(),
            "Para\r\n\r\nPara 2\r\n\tindented\r\n".into(),
            "Line 1\rLine 2\r\rLine 3\r\n".into(),
            "A  \nB\\\nC\n".into(),
            "> ```rust\n> let q = 1;\n> ```\n\nAfter\n".into(),
            "- item\n  ```py\n  x = \"\"\"a\n  b\"\"\"\n  ```\n\n- item 2\n".into(),
            "> - quoted list 1\n> - quoted list 2\n>\n> lazy?\n".into(),
            "### H3 ###\n\n#### H4 ####\n\nPara\n".into(),
            "Para with **bold *italic* `code`** and ~~strike~~.\n\nNext.\n".into(),
            "한글 문단\n\n| 열1 | 열2 |\n| --- | --- |\n| 값 🚀 | 값 ✨ |\n".into(),
            "Para\n[notdef]: https://example.com\n\nAfter\n".into(),
            "[a]: https://a.com\n[b]: https://b.com\n\nUse [a] and [b].\n".into(),
            "\n\n# Leading newlines\n\nPara\n".into(),
            "   \n\nPara after spaces\n\nNext\n".into(),
            "1) paren list\n\n2) second\n".into(),
            "* star\n  + plus\n    - minus\n\n* loose\n".into(),
            "Para\n# Heading no blank\nPara 2\n".into(),
            "Para\n> Quote no blank\nPara 2\n".into(),
            "Para\n- list no blank\n- item 2\n".into(),
            "Para\n```js\nconst a = `x\ny`;\n```\nPara 2\n".into(),
            "| a | b |\n| - | - |\n# Heading ends table\nPara\n".into(),
            "```diff\n-old\n+new\n```\n\nDone\n".into(),
            "Inline $x^2 + y^2$ and \\(a + b\\) math.\n\n$$E = mc^2$$\n".into(),
            "   $$\nindented block math\n\nline 2\n   $$\n\nAfter\n".into(),
            "Multi\n\n\n\nBlank\n\n\nLines\n".into(),
        ];
        assert!(docs.len() >= 55);

        // Deterministic xorshift64 PRNG for reproducible randomized chunk boundaries.
        let mut rng: u64 = 0x5eed_cafe_10ab_cdef;
        let mut next_chunk = || -> usize {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng % 23) as usize + 1
        };

        for (doc_idx, doc) in docs.iter().enumerate() {
            let mut streaming = Markdown::new(
                "",
                1,
                0,
                test_theme(doc_idx % 2 == 0),
                None,
                MarkdownOptions::default(),
            );
            streaming.set_streaming(true);

            let mut pos = 0usize;
            while pos < doc.len() {
                let step = next_chunk();
                let mut next = (pos + step).min(doc.len());
                while next < doc.len() && !doc.is_char_boundary(next) {
                    next += 1;
                }
                pos = next;
                let prefix = &doc[..pos];
                streaming.set_text(prefix);
                let actual = streaming.render(72);

                let mut oneshot = Markdown::new(
                    prefix,
                    1,
                    0,
                    test_theme(doc_idx % 2 == 0),
                    None,
                    MarkdownOptions::default(),
                );
                let expected = oneshot.render(72);
                assert_eq!(
                    actual, expected,
                    "fuzz doc #{doc_idx} mismatch at pos={pos}\ndoc={doc:?}"
                );
            }
        }
    });
}
