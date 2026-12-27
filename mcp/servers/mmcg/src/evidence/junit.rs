use super::{truncate_text, xml_attribute, xml_unescape, SourceFailure, MAX_SOURCE_FACTS};
use quick_xml::events::Event;
use quick_xml::Reader;
use std::time::Instant;

const MAX_MESSAGE_CHARS: usize = 500;

pub(super) struct ParsedJunit {
    pub cases: Vec<JunitCase>,
    pub facts_total: usize,
    pub partial: bool,
    pub invalid_records: bool,
    pub work_limited: bool,
    pub deadline_reached: bool,
    /// A suite declares more tests, or failures and errors, than its
    /// testcases show.
    pub totals_mismatch: bool,
}

/// A JUnit testcase with its passed, failed, error, or skipped outcome.
///
/// Duration is stored in milliseconds. File and class are optional, and parsed
/// names and diagnostic messages are truncated before the record is returned.
pub(super) struct JunitCase {
    pub file: Option<String>,
    pub name: String,
    pub class_name: Option<String>,
    pub status: JunitStatus,
    pub message: String,
    pub duration_ms: u64,
}

#[derive(Clone, Copy)]
pub(super) enum JunitStatus {
    Passed,
    Failed,
    Error,
    Skipped,
}

struct CaseBuilder {
    file: Option<String>,
    name: String,
    class_name: Option<String>,
    status: JunitStatus,
    message: String,
    duration_ms: u64,
    detail: Option<Vec<char>>,
    failed: bool,
    errored: bool,
}

impl CaseBuilder {
    fn from_event(event: &quick_xml::events::BytesStart<'_>) -> Self {
        Self {
            file: xml_attribute(event, "file"),
            name: xml_attribute(event, "name")
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "unnamed testcase".into()),
            class_name: xml_attribute(event, "classname"),
            status: JunitStatus::Passed,
            message: String::new(),
            duration_ms: xml_attribute(event, "time")
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|value| value.is_finite() && *value >= 0.0)
                .map(|seconds| (seconds * 1_000.0).round().min(u64::MAX as f64) as u64)
                .unwrap_or(0),
            detail: None,
            failed: false,
            errored: false,
        }
    }

    fn start_detail(&mut self, status: JunitStatus, event: &quick_xml::events::BytesStart<'_>) {
        self.failed |= matches!(status, JunitStatus::Failed);
        self.errored |= matches!(status, JunitStatus::Error);
        self.status = status;
        self.message = xml_attribute(event, "message").unwrap_or_default();
        self.detail = Some(Vec::new());
    }

    fn append_detail(&mut self, text: &str) {
        let Some(detail) = &mut self.detail else {
            return;
        };
        if detail.len() > MAX_MESSAGE_CHARS {
            return;
        }
        let text = if detail.is_empty() {
            text.trim_start()
        } else {
            text
        };
        let mut chars = text.chars();
        detail.extend(chars.by_ref().take(MAX_MESSAGE_CHARS - detail.len()));
        if !chars.as_str().trim().is_empty() {
            detail.push('…');
        }
    }

    fn end_detail(&mut self) {
        if let Some(mut text) = self.detail.take() {
            while text.last().is_some_and(|c| c.is_whitespace()) {
                text.pop();
            }
            if !self.message.is_empty() && !text.is_empty() {
                self.message.push_str(" · ");
            }
            self.message.extend(text);
        }
    }

    fn finish(self, totals: &mut SuiteTotals) -> JunitCase {
        totals.tests += 1;
        totals.failures += usize::from(self.failed);
        totals.errors += usize::from(self.errored);
        JunitCase {
            file: self.file,
            name: truncate_text(&self.name, 200),
            class_name: self.class_name.map(|value| truncate_text(&value, 240)),
            status: self.status,
            message: truncate_text(&self.message, MAX_MESSAGE_CHARS),
            duration_ms: self.duration_ms,
        }
    }
}

#[derive(Default)]
struct SuiteTotals {
    tests: usize,
    failures: usize,
    errors: usize,
}

impl SuiteTotals {
    fn expected_at_end(&self, event: &quick_xml::events::BytesStart<'_>) -> Self {
        let count = |name| {
            xml_attribute(event, name)
                .and_then(|value| value.parse().ok())
                .unwrap_or(0)
        };
        Self {
            tests: self.tests.saturating_add(count("tests")),
            failures: self.failures.saturating_add(count("failures")),
            errors: self.errors.saturating_add(count("errors")),
        }
    }

    fn short_of(&self, expected: &Self) -> bool {
        self.tests < expected.tests
            || self.failures < expected.failures
            || self.errors < expected.errors
    }
}

/// Parse JUnit XML testcases, including outcome details and elapsed times.
///
/// XML reader failures, input with no suite or testcase element, and input
/// that ends with an open element return `InvalidFormat`. After a suite or
/// testcase is recognized, limits, incomplete records and suites whose
/// declared totals exceed their testcases are reported through flags; a
/// deadline reached before that recognition also returns `InvalidFormat`.
pub(super) fn parse(bytes: &[u8], deadline: Option<Instant>) -> Result<ParsedJunit, SourceFailure> {
    let mut reader = Reader::from_reader(bytes);
    reader.config_mut().expand_empty_elements = true;
    let mut cases = Vec::new();
    let mut current = None;
    let mut facts_total = 0usize;
    let mut partial = false;
    let mut invalid_records = false;
    let mut work_limited = false;
    let mut deadline_reached = false;
    let mut saw_suite = false;
    let mut events = 0usize;
    let mut depth = 0usize;
    let mut suites = Vec::new();
    let mut totals = SuiteTotals::default();
    let mut totals_mismatch = false;

    loop {
        if events.is_multiple_of(4_096) && deadline.is_some_and(|value| Instant::now() >= value) {
            partial = true;
            deadline_reached = true;
            break;
        }
        events += 1;
        let event = reader
            .read_event()
            .map_err(|_| SourceFailure::InvalidFormat)?;
        // quick-xml rejects an unmatched end tag, so this cannot underflow.
        match &event {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth -= 1,
            _ => {}
        }
        match event {
            Event::Start(event) => match event.local_name().as_ref() {
                "testsuites" | "testsuite" => {
                    saw_suite = true;
                    suites.push(totals.expected_at_end(&event));
                }
                "testcase" => {
                    saw_suite = true;
                    if facts_total >= MAX_SOURCE_FACTS {
                        partial = true;
                        work_limited = true;
                        break;
                    }
                    facts_total += 1;
                    current = Some(CaseBuilder::from_event(&event));
                }
                "failure" => {
                    if let Some(case) = current.as_mut() {
                        case.start_detail(JunitStatus::Failed, &event);
                    }
                }
                "error" => {
                    if let Some(case) = current.as_mut() {
                        case.start_detail(JunitStatus::Error, &event);
                    }
                }
                "skipped" => {
                    if let Some(case) = current.as_mut() {
                        case.start_detail(JunitStatus::Skipped, &event);
                    }
                }
                _ => {}
            },
            Event::Text(text) => {
                if let Some(case) = &mut current {
                    case.append_detail(text.as_ref());
                }
            }
            Event::CData(text) => {
                if let Some(case) = &mut current {
                    case.append_detail(text.as_ref());
                }
            }
            Event::GeneralRef(reference) => {
                if let Some(case) = current.as_mut().filter(|case| case.detail.is_some()) {
                    case.append_detail(&xml_unescape(&format!("&{};", reference.as_ref()))?);
                }
            }
            Event::End(event) => match event.local_name().as_ref() {
                "testsuites" | "testsuite" => {
                    if let Some(suite) = suites.pop() {
                        totals_mismatch |= totals.short_of(&suite);
                    }
                }
                "testcase" => {
                    if let Some(case) = current.take() {
                        cases.push(case.finish(&mut totals));
                    } else {
                        partial = true;
                        invalid_records = true;
                    }
                }
                "failure" | "error" | "skipped" => {
                    if let Some(case) = current.as_mut() {
                        case.end_detail();
                    }
                }
                _ => {}
            },
            // A report cut between two complete elements still parses, so
            // only the open element count shows that it ended early.
            Event::Eof if depth > 0 => return Err(SourceFailure::InvalidFormat),
            Event::Eof => break,
            _ => {}
        }
    }
    if current.is_some() {
        partial = true;
        invalid_records = true;
    }
    if !saw_suite {
        return Err(SourceFailure::InvalidFormat);
    }
    Ok(ParsedJunit {
        cases,
        facts_total,
        partial: partial || totals_mismatch,
        invalid_records,
        work_limited,
        deadline_reached,
        totals_mismatch,
    })
}
