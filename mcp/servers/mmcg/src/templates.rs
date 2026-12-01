//! Compile-time template constants and utilities.
//!
//! Templates are embedded via `include_str!` so the published crate is
//! self-contained. `scripts/validate.py` enforces parity between the
//! crate-local copies and the repository sources.

/// Generic CONTEXT.md scaffold (stack-agnostic).
pub const CONTEXT_TEMPLATE: &str = include_str!("../templates/context.md");

/// Mastermind workflow CLAUDE.md template.
pub const WORKFLOW_TEMPLATE: &str = include_str!("../templates/workflow.md");

/// Markers around the workflow section that `init` owns in CLAUDE.md and
/// AGENTS.md. Text outside them belongs to the project.
pub const WORKFLOW_BLOCK_BEGIN: &str =
    "<!-- mastermind:workflow:begin (managed by `mastermind init`, edits inside are replaced) -->";
pub const WORKFLOW_BLOCK_END: &str = "<!-- mastermind:workflow:end -->";
const WORKFLOW_HEADING: &str = "## Mastermind workflow";

/// Template text after its frontmatter.
fn workflow_template_body() -> &'static str {
    WORKFLOW_TEMPLATE
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .map_or(WORKFLOW_TEMPLATE, |(_, body)| body)
        .trim_start()
}

fn workflow_section() -> &'static str {
    let body = workflow_template_body();
    let start = body
        .find(WORKFLOW_HEADING)
        .expect("workflow template has the workflow heading");
    body[start..].trim_end()
}

/// The managed block, markers included.
pub fn workflow_block() -> String {
    format!(
        "{WORKFLOW_BLOCK_BEGIN}\n{}\n{WORKFLOW_BLOCK_END}",
        workflow_section()
    )
}

/// A new instructions file: the project header with placeholders, then the
/// managed block.
pub fn new_instructions_file() -> String {
    let body = workflow_template_body();
    let header = body[..body.find(WORKFLOW_HEADING).expect("workflow heading")].trim_end();
    format!("{header}\n\n{}\n", workflow_block())
}

#[derive(Debug, PartialEq, Eq)]
pub enum WorkflowBlock {
    /// No markers. `legacy` is true when the text still has the workflow
    /// heading that older `init` versions wrote without markers.
    Missing {
        legacy: bool,
    },
    Current,
    Outdated,
}

/// First index of `marker` that is a standalone HTML comment at the start of
/// a line, and sits outside a fenced or indented code block, a list item, a
/// blockquote, a larger HTML element, or inline code. In an HTML block the
/// comment must be a top-level node of the fragment. Trailing text on the
/// same line is not live.
fn find_unfenced(text: &str, marker: &str) -> Option<usize> {
    crate::document_sections::first_live_workflow_marker(text, marker)
}

fn block_span(text: &str) -> Result<Option<(usize, usize)>, String> {
    let begin = find_unfenced(text, WORKFLOW_BLOCK_BEGIN);
    let end = find_unfenced(text, WORKFLOW_BLOCK_END);
    let duplicate =
        |marker: &str, at: usize| find_unfenced(&text[at + marker.len()..], marker).is_some();
    match (begin, end) {
        (None, None) => Ok(None),
        (Some(begin), Some(end))
            if begin < end
                && !duplicate(WORKFLOW_BLOCK_BEGIN, begin)
                && !duplicate(WORKFLOW_BLOCK_END, end) =>
        {
            Ok(Some((begin, end + WORKFLOW_BLOCK_END.len())))
        }
        _ => Err("the mastermind workflow markers are unpaired or repeated".into()),
    }
}

/// Block state of an instructions file. A CRLF block compares like an LF one.
pub fn workflow_block_state(text: &str) -> Result<WorkflowBlock, String> {
    Ok(match block_span(text)? {
        None => WorkflowBlock::Missing {
            legacy: legacy_section_span(text).is_some(),
        },
        Some((begin, end)) if text[begin..end].replace("\r\n", "\n") == workflow_block() => {
            WorkflowBlock::Current
        }
        Some(_) => WorkflowBlock::Outdated,
    })
}

/// Byte span of an unmarked workflow section that an older `init` wrote: from
/// its heading to the next top- or second-level heading outside a code fence,
/// or to the end of the file.
fn legacy_section_span(text: &str) -> Option<(usize, usize)> {
    let hidden = crate::document_sections::inactive_workflow_marker_spans(text);
    let mut offset = 0;
    let mut start = None;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_end();
        if !crate::document_sections::in_code_block(&hidden, offset) {
            if start.is_none() && trimmed == WORKFLOW_HEADING {
                start = Some(offset);
            } else if start.is_some() && (trimmed.starts_with("# ") || trimmed.starts_with("## ")) {
                return start.map(|start| (start, offset));
            }
        }
        offset += line.len();
    }
    start.map(|start| (start, text.len()))
}

/// Text with the current managed block, or `None` when it is already current.
/// Only the block changes: text outside it keeps its bytes, and the block uses
/// CRLF when the file does. An unmarked workflow section from an older `init`
/// is replaced whole, so the caller must keep a backup of the previous file.
/// Refreshing a marked block, or appending a block, leaves that text as it is
/// and does not need a backup.
pub fn with_workflow_block(text: &str) -> Result<Option<String>, String> {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let block = workflow_block().replace('\n', eol);
    match workflow_block_state(text)? {
        WorkflowBlock::Current => Ok(None),
        WorkflowBlock::Outdated => {
            let (begin, end) = block_span(text)?.expect("outdated block has markers");
            Ok(Some(format!("{}{block}{}", &text[..begin], &text[end..])))
        }
        WorkflowBlock::Missing { .. } => Ok(Some(match legacy_section_span(text) {
            Some((begin, end)) => {
                let rest = &text[end..];
                let gap = if rest.is_empty() {
                    eol.to_string()
                } else {
                    format!("{eol}{eol}")
                };
                format!("{}{block}{gap}{rest}", &text[..begin])
            }
            None if text.trim_end().is_empty() => format!("{block}{eol}"),
            None => format!("{}{eol}{eol}{block}{eol}", text.trim_end()),
        })),
    }
}

/// Strip the HTML-comment "instructions to the user" block from a template so
/// the written file contains only what the adopter uses. Looks for
/// `<!-- ─── COPY FROM HERE ─── -->` … `<!-- ─── COPY TO HERE ─── -->`; returns
/// the text unchanged if absent.
pub fn strip_comment(text: &str) -> String {
    const MARKER_OPEN: &str = "<!-- ─── COPY FROM HERE ─── -->";
    const MARKER_CLOSE: &str = "<!-- ─── COPY TO HERE ─── -->";
    if let Some(start) = text.find(MARKER_OPEN) {
        let body_start = start + MARKER_OPEN.len();
        let body_end = text[body_start..]
            .find(MARKER_CLOSE)
            .map(|i| body_start + i)
            .unwrap_or(text.len());
        text[body_start..body_end].trim().to_string() + "\n"
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_block_is_added_refreshed_and_left_alone_when_current() {
        let user = "# My project\n\nOwn rules.\n";
        let added = with_workflow_block(user).unwrap().unwrap();
        assert!(added.starts_with(user));
        assert_eq!(
            workflow_block_state(&added).unwrap(),
            WorkflowBlock::Current
        );
        assert_eq!(with_workflow_block(&added).unwrap(), None);

        let stale = added.replace("Use the lightest mode", "Use the old mode");
        assert_eq!(
            workflow_block_state(&stale).unwrap(),
            WorkflowBlock::Outdated
        );
        let edited = format!("{stale}\n## After\nkept\n");
        let refreshed = with_workflow_block(&edited).unwrap().unwrap();
        assert!(refreshed.starts_with(user));
        assert!(refreshed.ends_with("\n## After\nkept\n"));
        assert_eq!(
            workflow_block_state(&refreshed).unwrap(),
            WorkflowBlock::Current
        );
    }

    #[test]
    fn legacy_workflow_section_is_replaced_up_to_the_next_heading() {
        let legacy = strip_comment(WORKFLOW_TEMPLATE);
        let wrapped = with_workflow_block(&legacy).unwrap().unwrap();
        assert_eq!(
            workflow_block_state(&wrapped).unwrap(),
            WorkflowBlock::Current
        );
        assert_eq!(wrapped.matches(WORKFLOW_HEADING).count(), 1);

        let followed = format!("{legacy}\n## My rules\nkept\n");
        let wrapped = with_workflow_block(&followed).unwrap().unwrap();
        assert!(wrapped.ends_with(&format!("{WORKFLOW_BLOCK_END}\n\n## My rules\nkept\n")));

        // A section from an older template, or one with local edits, is
        // replaced up to the next heading of the same level.
        let older = format!(
            "# Project\n\n{}\n```sh\n# not a heading\n```\n\n## My rules\nkept\n",
            legacy.replace("Use the lightest mode", "Use my mode")
        );
        let replaced = with_workflow_block(&older).unwrap().unwrap();
        assert_eq!(
            workflow_block_state(&replaced).unwrap(),
            WorkflowBlock::Current
        );
        assert!(replaced.starts_with("# Project\n\n"));
        assert!(replaced.ends_with(&format!("{WORKFLOW_BLOCK_END}\n\n## My rules\nkept\n")));
        assert!(!replaced.contains("Use my mode"));

        // A heading shown inside a code fence is not a section to replace.
        let quoted = format!("Example:\n```md\n{WORKFLOW_HEADING}\n```\n");
        let appended = with_workflow_block(&quoted).unwrap().unwrap();
        assert!(appended.starts_with(&quoted));
        assert_eq!(
            workflow_block_state(&appended).unwrap(),
            WorkflowBlock::Current
        );
        assert_eq!(with_workflow_block(&replaced).unwrap(), None);
    }

    #[test]
    fn crlf_blocks_compare_like_lf_and_text_outside_the_block_keeps_its_bytes() {
        let crlf = |text: &str| text.replace('\n', "\r\n");
        let current = crlf(&new_instructions_file());
        assert_eq!(
            workflow_block_state(&current).unwrap(),
            WorkflowBlock::Current
        );
        assert_eq!(with_workflow_block(&current).unwrap(), None);

        let stale = current.replace("Use the lightest mode", "Use the old mode");
        let refreshed = with_workflow_block(&stale).unwrap().unwrap();
        assert_eq!(refreshed, current);

        let legacy = crlf(&strip_comment(WORKFLOW_TEMPLATE));
        let wrapped = with_workflow_block(&legacy).unwrap().unwrap();
        assert!(!wrapped.replace("\r\n", "").contains('\n'));
        assert_eq!(
            workflow_block_state(&wrapped).unwrap(),
            WorkflowBlock::Current
        );

        let mixed = "a\nb\r\n";
        let added = with_workflow_block(mixed).unwrap().unwrap();
        assert!(added.starts_with("a\nb\r\n\r\n"), "{added:?}");
    }

    #[test]
    fn workflow_markers_inside_fences_are_ignored() {
        let example = format!(
            "# Guide\n\nExample:\n```md\n{WORKFLOW_BLOCK_BEGIN}\nold example\n{WORKFLOW_BLOCK_END}\n```\n"
        );
        assert_eq!(
            workflow_block_state(&example).unwrap(),
            WorkflowBlock::Missing { legacy: false }
        );
        let added = with_workflow_block(&example).unwrap().unwrap();
        assert!(added.starts_with(&example));
        assert_eq!(
            workflow_block_state(&added).unwrap(),
            WorkflowBlock::Current
        );
        assert!(added.contains("old example"));
        assert_eq!(added.matches(WORKFLOW_BLOCK_BEGIN).count(), 2);
        assert_eq!(with_workflow_block(&added).unwrap(), None);

        let stale = added.replace("Use the lightest mode", "Use an old mode");
        let refreshed = with_workflow_block(&stale).unwrap().unwrap();
        assert!(refreshed.contains("old example"));
        assert!(refreshed.contains("Use the lightest mode"));
        assert!(!refreshed[example.len()..].contains("Use an old mode"));
    }

    #[test]
    fn workflow_markers_follow_commonmark_fence_rules() {
        // A different fence marker inside an open fence does not close it.
        let nested = format!(
            "# Guide\n\n```md\n~~~\n{WORKFLOW_BLOCK_BEGIN}\nhidden\n{WORKFLOW_BLOCK_END}\n~~~\n```\n"
        );
        assert_eq!(
            workflow_block_state(&nested).unwrap(),
            WorkflowBlock::Missing { legacy: false }
        );

        // A shorter run does not close a longer opener, and a closer with
        // trailing text is not a closer.
        let longer = format!(
            "# Guide\n\n````md\n```\n{WORKFLOW_BLOCK_BEGIN}\nhidden\n{WORKFLOW_BLOCK_END}\n``` trailing\n````\n"
        );
        assert_eq!(
            workflow_block_state(&longer).unwrap(),
            WorkflowBlock::Missing { legacy: false }
        );

        // Up to three spaces may indent a fence.
        let indented = format!(
            "# Guide\n\n   ```\n{WORKFLOW_BLOCK_BEGIN}\nhidden\n{WORKFLOW_BLOCK_END}\n   ```\n"
        );
        assert_eq!(
            workflow_block_state(&indented).unwrap(),
            WorkflowBlock::Missing { legacy: false }
        );

        // Four leading spaces do not open a fence, so the markers are live.
        let not_a_fence =
            format!("# Guide\n\n    ```\n{WORKFLOW_BLOCK_BEGIN}\n{WORKFLOW_BLOCK_END}\n    ```\n");
        assert_eq!(
            workflow_block_state(&not_a_fence).unwrap(),
            WorkflowBlock::Outdated
        );
    }

    #[test]
    fn workflow_markers_inside_html_blocks_are_ignored() {
        let example = format!(
            "# Guide\n\n<pre>\n{WORKFLOW_BLOCK_BEGIN}\nold example\n{WORKFLOW_BLOCK_END}\n</pre>\n"
        );
        assert_eq!(
            workflow_block_state(&example).unwrap(),
            WorkflowBlock::Missing { legacy: false }
        );
        let added = with_workflow_block(&example).unwrap().unwrap();
        assert!(added.starts_with(&example), "{added}");
        assert_eq!(
            workflow_block_state(&added).unwrap(),
            WorkflowBlock::Current
        );
        assert!(added.contains("old example"));
        assert_eq!(added.matches(WORKFLOW_BLOCK_BEGIN).count(), 2);

        let wrapped = format!(
            "# Guide\n\n<div>\n{WORKFLOW_BLOCK_BEGIN}\nhidden\n{WORKFLOW_BLOCK_END}\n</div>\n"
        );
        assert_eq!(
            workflow_block_state(&wrapped).unwrap(),
            WorkflowBlock::Missing { legacy: false }
        );
    }

    #[test]
    fn workflow_markers_inside_inline_code_are_ignored() {
        let quoted_begin = format!("# Guide\n\nSee ``{WORKFLOW_BLOCK_BEGIN}`` in an example.\n");
        assert_eq!(
            workflow_block_state(&quoted_begin).unwrap(),
            WorkflowBlock::Missing { legacy: false }
        );
        let added = with_workflow_block(&quoted_begin).unwrap().unwrap();
        assert!(added.starts_with(&quoted_begin), "{added}");
        assert!(added.contains('`'));
        assert_eq!(
            workflow_block_state(&added).unwrap(),
            WorkflowBlock::Current
        );
        assert_eq!(added.matches(WORKFLOW_BLOCK_BEGIN).count(), 2);

        let quoted_pair =
            format!("# Guide\n\nSee ``{WORKFLOW_BLOCK_BEGIN}`` and `{WORKFLOW_BLOCK_END}` here.\n");
        assert_eq!(
            workflow_block_state(&quoted_pair).unwrap(),
            WorkflowBlock::Missing { legacy: false }
        );
        let added = with_workflow_block(&quoted_pair).unwrap().unwrap();
        assert!(added.starts_with(&quoted_pair), "{added}");
        assert!(quoted_pair.contains('`') && added.contains(&quoted_pair));
        assert_eq!(
            workflow_block_state(&added).unwrap(),
            WorkflowBlock::Current
        );
        assert_eq!(added.matches(WORKFLOW_BLOCK_BEGIN).count(), 2);
        assert_eq!(added.matches(WORKFLOW_BLOCK_END).count(), 2);
    }

    #[test]
    fn unpaired_workflow_markers_are_rejected() {
        let block = workflow_block();
        for text in [
            WORKFLOW_BLOCK_BEGIN.to_string(),
            format!("{WORKFLOW_BLOCK_END}\n{WORKFLOW_BLOCK_BEGIN}"),
            format!("{block}\n{block}"),
        ] {
            assert!(with_workflow_block(&text).is_err(), "{text}");
        }
    }

    #[test]
    fn new_instructions_file_keeps_placeholders_outside_the_block() {
        let file = new_instructions_file();
        assert!(!file.starts_with("---"));
        let begin = file.find(WORKFLOW_BLOCK_BEGIN).unwrap();
        assert!(file[..begin].contains("<PROJECT_NAME>"));
        assert!(!file[begin..].contains("<PROJECT_NAME>"));
        assert_eq!(workflow_block_state(&file).unwrap(), WorkflowBlock::Current);
    }

    /// CONTEXT stays stack-agnostic: one scaffold for every detected stack.
    /// Stack facts and commands are derivable and belong in CLAUDE.md;
    /// per-stack templates caused unverified assumptions and schema drift in
    /// durable project memory.
    #[test]
    fn context_template_carries_the_lean_contract() {
        for heading in ["## Identity", "## Active goals", "## Decision log"] {
            assert!(CONTEXT_TEMPLATE.contains(heading), "missing {heading}");
        }
        for field in [
            "Status",
            "Supersedes",
            "Provenance",
            "Evidence",
            "Reusable lesson",
        ] {
            assert!(CONTEXT_TEMPLATE.contains(field), "missing {field}");
        }
        assert!(
            !CONTEXT_TEMPLATE.contains("Pre-seeded with"),
            "generic gotchas"
        );
    }

    #[test]
    fn catching_live_markers_directly_after_a_type6_or_type7_html_close_without_a_blank_line() {
        let b = WORKFLOW_BLOCK_BEGIN;
        let e = WORKFLOW_BLOCK_END;
        let cases = [
            (
                "div",
                format!("# Guide\n\n<div>\nhello\n</div>\n{b}\nUSERTEXT\n{e}\n"),
            ),
            (
                "details",
                format!("# Guide\n\n<details>\nnote\n</details>\n{b}\nUSERTEXT\n{e}\n"),
            ),
            (
                "span type 7",
                format!("# Guide\n\n<span class=\"x\">\nhi\n</span>\n{b}\nUSERTEXT\n{e}\n"),
            ),
        ];
        for (label, text) in cases {
            assert_eq!(
                workflow_block_state(&text).unwrap(),
                WorkflowBlock::Outdated,
                "{label}: a managed block directly after the closing tag should stay live"
            );
            let next = with_workflow_block(&text).unwrap().unwrap();
            assert_eq!(
                next.matches(b).count(),
                1,
                "{label}: init should replace the live block, not append a second copy"
            );
            assert!(
                !next.contains("USERTEXT"),
                "{label}: the outdated live body should be replaced"
            );

            let crlf = text.replace('\n', "\r\n");
            assert_eq!(
                workflow_block_state(&crlf).unwrap(),
                WorkflowBlock::Outdated,
                "{label} with CRLF: a managed block after the closing tag should stay live"
            );
            let next = with_workflow_block(&crlf).unwrap().unwrap();
            assert_eq!(
                next.matches(b).count(),
                1,
                "{label} with CRLF: init should replace the live block, not append a second copy"
            );
            assert!(
                !next.contains("USERTEXT"),
                "{label} with CRLF: the outdated live body should be replaced"
            );
        }
    }

    #[test]
    fn catching_markers_in_indented_code_are_not_live() {
        let b = WORKFLOW_BLOCK_BEGIN;
        let e = WORKFLOW_BLOCK_END;
        let text = format!("# Guide\n\n    {b}\n    HIDDENTEXT\n    {e}\n\nlive\n");
        assert_eq!(
            workflow_block_state(&text).unwrap(),
            WorkflowBlock::Missing { legacy: false },
            "markers in indented code should be skipped like fenced examples"
        );
        let next = with_workflow_block(&text).unwrap().unwrap();
        assert!(
            next.contains("HIDDENTEXT"),
            "init must not eat the indented example"
        );
        assert!(next.contains("live"));
        assert_eq!(next.matches(b).count(), 2);
    }

    #[test]
    fn catching_markers_in_links_and_images_are_not_live() {
        let b = WORKFLOW_BLOCK_BEGIN;
        let e = WORKFLOW_BLOCK_END;
        // Each fixture keeps the example marker inside the link or image, so
        // a following line-start end marker is not needed. A line-start end
        // after a hidden begin is still unpaired and must fail closed.
        for (label, text) in [
            (
                "link destination",
                format!("# Guide\n\n[see](https://example.com/{b})\n"),
            ),
            (
                "link text",
                format!("# Guide\n\n[{b}](https://example.com/)\n"),
            ),
            (
                "autolink",
                format!("# Guide\n\n<https://example.com/{b}>\n"),
            ),
            (
                "image alt",
                format!("# Guide\n\n![{b}](https://example.com/x.png)\n"),
            ),
        ] {
            let state = workflow_block_state(&text).unwrap();
            assert_eq!(
                state,
                WorkflowBlock::Missing { legacy: false },
                "{label}: example markers in a link or image should be skipped, got {state:?}"
            );
        }

        let unpaired_end_after_link = format!("# Guide\n\n[see](https://example.com/{b})\n{e}\n");
        assert!(
            with_workflow_block(&unpaired_end_after_link).is_err(),
            "a line-start end after a non-live begin must stay unpaired"
        );
    }

    #[test]
    fn a_wrapper_comment_still_fails_closed_when_only_the_end_marker_is_live() {
        let wrapped = format!("<!-- wrap\n{WORKFLOW_BLOCK_BEGIN}\n{WORKFLOW_BLOCK_END}\n-->\n");
        assert!(
            with_workflow_block(&wrapped).is_err(),
            "a begin inside a wrapping comment must not leave a live end unpaired without an error"
        );
    }

    #[test]
    fn catching_a_same_line_html_open_and_close_leaves_the_next_marker_live() {
        let b = WORKFLOW_BLOCK_BEGIN;
        let e = WORKFLOW_BLOCK_END;
        let text = format!("# Guide\n\n<div>hello</div>\n{b}\nUSERTEXT\n{e}\n");
        assert_eq!(
            workflow_block_state(&text).unwrap(),
            WorkflowBlock::Outdated,
            "a managed block after a same-line open and close should stay live"
        );
        let next = with_workflow_block(&text).unwrap().unwrap();
        assert_eq!(
            next.matches(b).count(),
            1,
            "init should replace the live block, not append a second copy"
        );
        assert!(
            !next.contains("USERTEXT"),
            "the outdated live body should be replaced"
        );
    }

    #[test]
    fn catching_a_void_hr_or_br_leaves_the_next_marker_live() {
        let b = WORKFLOW_BLOCK_BEGIN;
        let e = WORKFLOW_BLOCK_END;
        for (label, html) in [("br", "<br>"), ("hr", "<hr>")] {
            let text = format!("# Guide\n\n{html}\n{b}\nUSERTEXT\n{e}\n");
            assert_eq!(
                workflow_block_state(&text).unwrap(),
                WorkflowBlock::Outdated,
                "{label}: a managed block after a void tag should stay live"
            );
            let next = with_workflow_block(&text).unwrap().unwrap();
            assert_eq!(
                next.matches(b).count(),
                1,
                "{label}: init should replace the live block, not append a second copy"
            );
            assert!(
                !next.contains("USERTEXT"),
                "{label}: the outdated live body should be replaced"
            );
        }
    }

    #[test]
    fn catching_an_unclosed_inner_tag_does_not_hide_a_marker_after_the_outer_closer() {
        let b = WORKFLOW_BLOCK_BEGIN;
        let e = WORKFLOW_BLOCK_END;
        let text = format!("# Guide\n\n<div>\n<span>\nnote\n</div>\n{b}\nUSERTEXT\n{e}\n");
        assert_eq!(
            workflow_block_state(&text).unwrap(),
            WorkflowBlock::Outdated,
            "a managed block after the outer closer should stay live when an inner tag is left open"
        );
        let next = with_workflow_block(&text).unwrap().unwrap();
        assert_eq!(
            next.matches(b).count(),
            1,
            "init should replace the live block, not append a second copy"
        );
        assert!(
            !next.contains("USERTEXT"),
            "the outdated live body should be replaced"
        );
    }

    #[test]
    fn catching_a_mismatched_html_closer_does_not_make_example_markers_live() {
        let b = WORKFLOW_BLOCK_BEGIN;
        let e = WORKFLOW_BLOCK_END;
        let text = format!("# Guide\n\n<div>\n{b}\nUSERTEXT\n{e}\n</span>\n");
        assert_eq!(
            workflow_block_state(&text).unwrap(),
            WorkflowBlock::Missing { legacy: false },
            "example markers inside an unclosed element must not go live after a mismatched closer"
        );
        let next = with_workflow_block(&text).unwrap().unwrap();
        assert!(
            next.contains("USERTEXT"),
            "example body inside the unclosed element must be kept"
        );
        assert_eq!(
            next.matches(b).count(),
            2,
            "init should append a live block and leave the example markers as they are"
        );
    }

    #[test]
    fn catching_markers_in_a_list_item_are_not_live() {
        let b = WORKFLOW_BLOCK_BEGIN;
        let e = WORKFLOW_BLOCK_END;
        let text = format!("# Guide\n\n- example\n  {b}\n  USERTEXT\n  {e}\n");
        assert_eq!(
            workflow_block_state(&text).unwrap(),
            WorkflowBlock::Missing { legacy: false },
            "markers inside a list item must not be treated as the managed block"
        );
        let next = with_workflow_block(&text).unwrap().unwrap();
        assert!(
            next.contains("USERTEXT"),
            "example body inside the list item must be kept"
        );
        assert_eq!(
            next.matches(b).count(),
            2,
            "init should append a live block and leave the list item markers as they are"
        );
    }

    #[test]
    fn catching_markers_in_a_blockquote_are_not_live() {
        let b = WORKFLOW_BLOCK_BEGIN;
        let e = WORKFLOW_BLOCK_END;
        let text = format!("# Guide\n\n> {b}\n> USERTEXT\n> {e}\n");
        assert_eq!(
            workflow_block_state(&text).unwrap(),
            WorkflowBlock::Missing { legacy: false },
            "markers inside a blockquote must not be treated as the managed block"
        );
        let next = with_workflow_block(&text).unwrap().unwrap();
        assert!(
            next.contains("USERTEXT"),
            "example body inside the blockquote must be kept"
        );
        assert_eq!(
            next.matches(b).count(),
            2,
            "init should append a live block and leave the quoted markers as they are"
        );
    }

    #[test]
    fn catching_trailing_text_on_a_marker_line_is_not_live() {
        let b = WORKFLOW_BLOCK_BEGIN;
        let e = WORKFLOW_BLOCK_END;
        let both = format!("# Guide\n\n{b} leftover\nUSERTEXT\n{e} leftover\n");
        assert_eq!(
            workflow_block_state(&both).unwrap(),
            WorkflowBlock::Missing { legacy: false },
            "trailing text on both marker lines must leave the markers not live"
        );
        let next = with_workflow_block(&both).unwrap().unwrap();
        assert!(
            next.contains("USERTEXT"),
            "example body after a non-live begin must be kept"
        );
        assert!(next.contains("leftover"));
        assert_eq!(
            next.matches(b).count(),
            2,
            "init should append a live block and leave the annotated markers as they are"
        );

        let unpaired = format!("# Guide\n\n{b} leftover\nUSERTEXT\n{e}\n");
        assert!(
            with_workflow_block(&unpaired).is_err(),
            "a live end after a non-live begin with trailing text must fail closed"
        );
    }

    #[test]
    fn catching_a_void_img_input_or_meta_leaves_the_next_marker_live() {
        let b = WORKFLOW_BLOCK_BEGIN;
        let e = WORKFLOW_BLOCK_END;
        for (label, html) in [
            ("img", "<img src=\"x.png\">"),
            ("input", "<input type=\"text\">"),
            ("meta", "<meta charset=\"utf-8\">"),
        ] {
            let text = format!("# Guide\n\n{html}\n{b}\nUSERTEXT\n{e}\n");
            assert_eq!(
                workflow_block_state(&text).unwrap(),
                WorkflowBlock::Outdated,
                "{label}: a managed block after a void tag should stay live"
            );
            let next = with_workflow_block(&text).unwrap().unwrap();
            assert_eq!(
                next.matches(b).count(),
                1,
                "{label}: init should replace the live block, not append a second copy"
            );
            assert!(
                !next.contains("USERTEXT"),
                "{label}: the outdated live body should be replaced"
            );
        }
    }

    #[test]
    fn catching_a_tab_before_the_begin_marker_stays_unpaired() {
        let text = format!("# Guide\n\n\t{WORKFLOW_BLOCK_BEGIN}\n{WORKFLOW_BLOCK_END}\n");
        assert!(
            with_workflow_block(&text).is_err(),
            "a tab-indented begin must leave a following live end unpaired"
        );
    }

    #[test]
    fn catching_identical_markers_inside_an_element_do_not_make_a_later_copy_live() {
        let b = WORKFLOW_BLOCK_BEGIN;
        let e = WORKFLOW_BLOCK_END;
        let text = format!("# Guide\n\n<div>\n{b}\nexample\n{e}\n</div>\n{b}\nUSERTEXT\n{e}\n");
        assert_eq!(
            workflow_block_state(&text).unwrap(),
            WorkflowBlock::Missing { legacy: false },
            "identical comments inside an element must not be mapped as the later top-level pair"
        );
        let next = with_workflow_block(&text).unwrap().unwrap();
        assert!(
            next.contains("USERTEXT"),
            "fail closed should leave the later block in place and append a current one"
        );
        assert_eq!(
            next.matches(b).count(),
            3,
            "init should append a current block rather than replace the later copy"
        );
    }
}
