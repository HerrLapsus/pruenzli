//! Resilient LLM JSON extraction, strict facet response decoding, and settled-ID codecs.

use crate::review::{
    normalize_rel_path, stable_finding_id, Facet, Finding, FindingStatus, HintAnswer, RiskLevel,
    RunnerSource, RunnerSpec, Severity,
};
use serde::Deserialize;
use std::collections::HashSet;

/// Decoded structured result from a single `(facet, runner)` execution.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedFacetOutput {
    pub findings: Vec<Finding>,
    pub takeaways: Vec<String>,
    pub hint_answers: Vec<HintAnswer>,
}

#[derive(Debug, Deserialize)]
struct RawFacetResponse {
    /// Required by the review schema so arbitrary JSON envelopes (`{}`, `{"error": ...}`)
    /// are never silently accepted as 0-finding success.
    findings: Option<Vec<RawFinding>>,
    #[serde(default)]
    takeaways: Option<Vec<String>>,
    #[serde(default)]
    hint_answers: Option<Vec<RawHintAnswer>>,
}

#[derive(Debug, Deserialize)]
struct RawFinding {
    #[serde(default)]
    severity: Option<String>,
    #[serde(default)]
    impact: Option<String>,
    #[serde(default)]
    likelihood: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    line: Option<usize>,
    #[serde(default)]
    end_line: Option<usize>,
    #[serde(default)]
    suggestion: Option<String>,
    #[serde(default)]
    confidence: Option<f32>,
}

#[derive(Debug, Deserialize)]
struct RawHintAnswer {
    #[serde(default)]
    hint: Option<String>,
    #[serde(default)]
    answer: Option<String>,
}

/// Validate that a settled finding ID matches strict `[A-Za-z0-9_-]{1,64}`.
pub fn is_valid_settled_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Extract candidate JSON object slices from raw LLM output in $O(n)$ time:
/// 1. Line-delimited fenced blocks (` ```json ... ``` ` or 4+ backtick fences), immune to embedded backticks
/// 2. Whole trimmed output if it starts with `{`
/// 3. Balanced top-level `{ ... }` objects respecting quoted strings & escapes
pub fn extract_json_candidates(raw: &str) -> Vec<&str> {
    let mut candidates: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();

    // 1. Line-based Markdown fence scanner (`>= 3` backticks at line start, closed by `>= N` backticks)
    let mut open_fence_len: Option<usize> = None;
    let mut body_start: usize = 0;
    let mut offset: usize = 0;

    for raw_line in raw.split_inclusive('\n') {
        let line_len = raw_line.len();
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim_start();
        let tick_count = trimmed.bytes().take_while(|&b| b == b'`').count();

        if let Some(fence_len) = open_fence_len {
            let after_ticks = trimmed[tick_count..].trim();
            if tick_count >= fence_len && after_ticks.is_empty() {
                let body = raw[body_start..offset].trim();
                if body.starts_with('{') && body.ends_with('}') && seen.insert(body) {
                    candidates.push(body);
                }
                open_fence_len = None;
            }
        } else if tick_count >= 3 {
            let info = trimmed[tick_count..].trim();
            if !info.contains('`') {
                open_fence_len = Some(tick_count);
                body_start = offset + line_len;
            }
        }
        offset += line_len;
    }

    // 2. Whole trimmed body
    let trimmed = raw.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') && seen.insert(trimmed) {
        candidates.push(trimmed);
    }

    // 3. Balanced top-level `{ ... }` objects
    let mut depth: usize = 0;
    let mut start: Option<usize> = None;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, ch) in raw.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => {
                if depth == 0 {
                    start = Some(idx);
                }
                depth += 1;
            }
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    if let Some(s) = start.take() {
                        let slice = &raw[s..=idx];
                        if seen.insert(slice) {
                            candidates.push(slice);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    candidates
}

/// Decode raw runner output into normalized domain `Finding`s, takeaways, and hint answers.
pub fn decode_facet_response(
    raw: &str,
    facet: Facet,
    runner: &RunnerSpec,
) -> Result<DecodedFacetOutput, String> {
    let candidates = extract_json_candidates(raw);
    if candidates.is_empty() {
        return Err(format!(
            "runner '{}' returned no JSON object for facet '{facet}'",
            runner.id
        ));
    }

    let mut last_err = "no JSON candidate contained a 'findings' array".to_string();
    for candidate in candidates {
        match serde_json::from_str::<RawFacetResponse>(candidate) {
            Ok(parsed) => {
                let Some(raw_findings) = parsed.findings else {
                    last_err = "JSON object is missing required 'findings' array".to_string();
                    continue;
                };

                let findings = raw_findings
                    .into_iter()
                    .filter(|f| {
                        f.title.as_deref().is_some_and(|t| !t.trim().is_empty())
                            || f.body.as_deref().is_some_and(|b| !b.trim().is_empty())
                    })
                    .map(|f| {
                        let path = f
                            .path
                            .as_deref()
                            .map(normalize_rel_path)
                            .filter(|p| !p.is_empty());
                        let line = f.line.filter(|&l| l > 0);
                        let end_line = f
                            .end_line
                            .filter(|&e| e > 0)
                            .map(|e| line.map_or(e, |s| e.max(s)));
                        let raw_body = f.body.as_deref().unwrap_or("").trim();
                        let raw_title = f.title.as_deref().unwrap_or("").trim();
                        let title = if raw_title.is_empty() {
                            raw_body
                                .lines()
                                .find(|l| !l.trim().is_empty())
                                .unwrap_or("Untitled finding")
                                .trim()
                                .chars()
                                .take(100)
                                .collect()
                        } else {
                            raw_title.to_string()
                        };
                        let body = if raw_body.is_empty() {
                            title.clone()
                        } else {
                            raw_body.to_string()
                        };
                        let severity =
                            Severity::parse_lossy(f.severity.as_deref().unwrap_or("nit"));
                        let impact = match f.impact.as_deref().map(str::trim) {
                            Some(s) if !s.is_empty() => RiskLevel::parse_lossy(s),
                            _ => default_risk_for_severity(severity),
                        };
                        let likelihood = match f.likelihood.as_deref().map(str::trim) {
                            Some(s) if !s.is_empty() => RiskLevel::parse_lossy(s),
                            _ => RiskLevel::Medium,
                        };
                        let id = stable_finding_id(facet, path.as_deref(), line, &title);
                        let suggestion = f
                            .suggestion
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty());
                        let confidence = f.confidence.map(|c| c.clamp(0.0, 1.0));
                        Finding {
                            id,
                            facet,
                            severity,
                            impact,
                            likelihood,
                            title,
                            body,
                            path,
                            line,
                            end_line,
                            suggestion,
                            snippet: None,
                            sources: vec![RunnerSource {
                                runner_id: runner.id.clone(),
                                runner_kind: runner.kind,
                                model: runner.display_model().to_string(),
                                facet,
                                confidence,
                            }],
                            agreement_count: 1,
                            status: FindingStatus::Open,
                        }
                    })
                    .collect();

                let takeaways = parsed
                    .takeaways
                    .unwrap_or_default()
                    .into_iter()
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect();

                let hint_answers = parsed
                    .hint_answers
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|h| {
                        let hint = h.hint?.trim().to_string();
                        let answer = h.answer?.trim().to_string();
                        if hint.is_empty() || answer.is_empty() {
                            return None;
                        }
                        Some(HintAnswer {
                            hint,
                            answer,
                            runner_id: runner.id.clone(),
                            facet,
                        })
                    })
                    .collect();

                return Ok(DecodedFacetOutput {
                    findings,
                    takeaways,
                    hint_answers,
                });
            }
            Err(err) => {
                last_err = err.to_string();
            }
        }
    }

    Err(format!(
        "runner '{}' produced invalid facet JSON for '{facet}': {last_err}",
        runner.id
    ))
}

fn default_risk_for_severity(severity: Severity) -> RiskLevel {
    match severity {
        Severity::Critical | Severity::High => RiskLevel::High,
        Severity::Medium => RiskLevel::Medium,
        Severity::Low | Severity::Nit => RiskLevel::Low,
    }
}

/// Compute a Markdown backtick fence guaranteed to be strictly longer than any backtick run in `content`.
pub fn safe_code_fence(content: &str) -> String {
    let mut max_run = 0usize;
    let mut current = 0usize;
    for ch in content.chars() {
        if ch == '`' {
            current += 1;
            if current > max_run {
                max_run = current;
            }
        } else {
            current = 0;
        }
    }
    "`".repeat(max_run.max(2) + 1)
}

/// Encode settled finding IDs to pretty JSON for `--settle` export/interchange.
pub fn encode_settled_json(ids: &[String]) -> String {
    serde_json::to_string_pretty(&serde_json::json!({ "settled_ids": ids }))
        .unwrap_or_else(|_| "{\"settled_ids\":[]}".to_string())
}

/// Decode settled finding IDs from either `{"settled_ids": [...]}` or a bare `["id1", "id2"]` JSON
/// array, strictly validating each ID as `[A-Za-z0-9_-]{1,64}`.
pub fn decode_settled_json(raw: &str) -> Result<Vec<String>, String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid settled JSON: {e}"))?;
    let arr = if let Some(a) = val.as_array() {
        a
    } else if let Some(a) = val.get("settled_ids").and_then(|v| v.as_array()) {
        a
    } else {
        return Err(
            "settled JSON must be an array or an object containing 'settled_ids'".to_string(),
        );
    };

    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err("settled_ids entries must be strings".to_string());
        };
        let trimmed = s.trim();
        if !is_valid_settled_id(trimmed) {
            return Err(format!(
                "invalid settled finding id '{trimmed}' (expected [A-Za-z0-9_-]{{1,64}})"
            ));
        }
        out.push(trimmed.to_string());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::RunnerKind;

    #[test]
    fn decodes_fenced_json_with_embedded_backticks_and_preceding_prose_json() {
        let raw = r#"
Note: avoid returning `{"error": "ignored"}` from handlers.

````json
{
  "findings": [
    {
      "severity": "high",
      "impact": null,
      "likelihood": "medium",
      "title": "",
      "body": "\nShell injection in custom runner.\nUse safe spawn.",
      "path": "crates/pruenzli-engine/src/proc.rs",
      "line": 22,
      "end_line": 28,
      "suggestion": "```rust\nCommand::new(prog)\n```",
      "confidence": 0.95
    }
  ],
  "takeaways": ["Ensure argv-only spawning everywhere."],
  "hint_answers": [{"hint": "Check shell safety", "answer": "Found 1 shell invocation."}]
}
````
Done!
"#;
        let runner = RunnerSpec::built_in(RunnerKind::Claude, None);
        let decoded = decode_facet_response(raw, Facet::Security, &runner).expect("decode");
        assert_eq!(decoded.findings.len(), 1);
        assert_eq!(decoded.findings[0].severity, Severity::High);
        assert_eq!(decoded.findings[0].impact, RiskLevel::High);
        assert_eq!(
            decoded.findings[0].title,
            "Shell injection in custom runner."
        );
        assert_eq!(decoded.findings[0].line, Some(22));
        assert_eq!(decoded.takeaways.len(), 1);
        assert_eq!(decoded.hint_answers.len(), 1);
    }

    #[test]
    fn rejects_error_envelopes_and_empty_objects() {
        let runner = RunnerSpec::built_in(RunnerKind::OpenAi, None);
        assert!(
            decode_facet_response(r#"{"error": "rate limit"}"#, Facet::Security, &runner).is_err()
        );
        assert!(decode_facet_response("{}", Facet::Security, &runner).is_err());
        assert!(decode_facet_response("not json at all", Facet::Security, &runner).is_err());
    }

    #[test]
    fn safe_code_fence_exceeds_embedded_backticks() {
        assert_eq!(safe_code_fence("plain code"), "```");
        assert_eq!(safe_code_fence("contains ``` nested"), "````");
    }

    #[test]
    fn settled_json_validates_ids_and_supports_bare_arrays() {
        let encoded = encode_settled_json(&["f-1".into(), "f-2".into()]);
        let decoded = decode_settled_json(&encoded).expect("decode");
        assert_eq!(decoded, vec!["f-1".to_string(), "f-2".to_string()]);

        let bare = decode_settled_json(r#"["f-abc", "f_123"]"#).expect("bare");
        assert_eq!(bare, vec!["f-abc".to_string(), "f_123".to_string()]);

        assert!(decode_settled_json(r#"["evil\ninjection"]"#).is_err());
        assert!(decode_settled_json(r#"{"other": []}"#).is_err());
    }
}
