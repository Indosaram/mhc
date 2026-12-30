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
        let mut streaming = Markdown::new(
            "",
            1,
            0,
            test_theme(true),
            None,
            MarkdownOptions::default(),
        );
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
        let mut streaming = Markdown::new(
            "",
            1,
            1,
            test_theme(true),
            None,
            MarkdownOptions::default(),
        );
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
