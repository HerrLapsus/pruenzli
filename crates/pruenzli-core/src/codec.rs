//! Resilient LLM JSON extraction, strict facet response decoding, and settled-ID codecs.

use crate::review::{
    normalize_rel_path, stable_finding_id, Facet, Finding, FindingStatus, HintAnswer, RiskLevel,
    RunnerSource, RunnerSpec, Severity,
};
use serde::Deserialize;

/// Decoded structured result from a single `(facet, runner)` execution.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedFacetOutput {
    pub findings: Vec<Finding>,
    pub takeaways: Vec<String>,
    pub hint_answers: Vec<HintAnswer>,
}

#[derive(Debug, Deserialize)]
struct RawFacetResponse {
    #[serde(default)]
    findings: Vec<RawFinding>,
    #[serde(default)]
    takeaways: Vec<String>,
    #[serde(default)]
    hint_answers: Vec<RawHintAnswer>,
}

#[derive(Debug, Deserialize)]
struct RawFinding {
    #[serde(default)]
    severity: String,
    #[serde(default)]
    impact: String,
    #[serde(default)]
    likelihood: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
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
    hint: String,
    #[serde(default)]
    answer: String,
}

/// Extract candidate JSON object slices from raw LLM output:
/// 1. Fenced ```json ... ``` or ``` ... ``` blocks first (in order)
/// 2. Whole trimmed output if it starts with `{`
/// 3. Balanced top-level `{ ... }` objects respecting quoted strings & escapes
pub fn extract_json_candidates(raw: &str) -> Vec<&str> {
    let mut candidates: Vec<&str> = Vec::new();

    // 1. Scan markdown code fences
    let mut search_from = 0usize;
    while let Some(rel_start) = raw[search_from..].find("```") {
        let fence_start = search_from + rel_start;
        let after_ticks = fence_start + 3;
        let Some(nl_rel) = raw[after_ticks..].find('\n') else {
            break;
        };
        let body_start = after_ticks + nl_rel + 1;
        let Some(close_rel) = raw[body_start..].find("```") else {
            break;
        };
        let body = raw[body_start..body_start + close_rel].trim();
        if body.starts_with('{') && body.ends_with('}') {
            candidates.push(body);
        }
        search_from = body_start + close_rel + 3;
    }

    // 2. Whole trimmed body
    let trimmed = raw.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') && !candidates.contains(&trimmed) {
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
                        if !candidates.contains(&slice) {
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

    let mut last_err = String::new();
    for candidate in candidates {
        match serde_json::from_str::<RawFacetResponse>(candidate) {
            Ok(parsed) => {
                let findings = parsed
                    .findings
                    .into_iter()
                    .filter(|f| !f.title.trim().is_empty() || !f.body.trim().is_empty())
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
                        let title = if f.title.trim().is_empty() {
                            f.body
                                .lines()
                                .next()
                                .unwrap_or("Untitled finding")
                                .trim()
                                .chars()
                                .take(100)
                                .collect()
                        } else {
                            f.title.trim().to_string()
                        };
                        let body = if f.body.trim().is_empty() {
                            title.clone()
                        } else {
                            f.body.trim().to_string()
                        };
                        let severity = Severity::parse_lossy(&f.severity);
                        let impact = if f.impact.trim().is_empty() {
                            default_risk_for_severity(severity)
                        } else {
                            RiskLevel::parse_lossy(&f.impact)
                        };
                        let likelihood = if f.likelihood.trim().is_empty() {
                            RiskLevel::Medium
                        } else {
                            RiskLevel::parse_lossy(&f.likelihood)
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
                    .into_iter()
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect();

                let hint_answers = parsed
                    .hint_answers
                    .into_iter()
                    .filter(|h| !h.hint.trim().is_empty() && !h.answer.trim().is_empty())
                    .map(|h| HintAnswer {
                        hint: h.hint.trim().to_string(),
                        answer: h.answer.trim().to_string(),
                        runner_id: runner.id.clone(),
                        facet,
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

/// Decode settled finding IDs from either `{"settled_ids": [...]}` or a bare `["id1", "id2"]` JSON array.
pub fn decode_settled_json(raw: &str) -> Result<Vec<String>, String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid settled JSON: {e}"))?;
    if let Some(arr) = val.as_array() {
        return Ok(arr
            .iter()
            .filter_map(|v| v.as_str().map(str::trim))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect());
    }
    if let Some(arr) = val.get("settled_ids").and_then(|v| v.as_array()) {
        return Ok(arr
            .iter()
            .filter_map(|v| v.as_str().map(str::trim))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect());
    }
    Err("settled JSON must be an array or an object containing 'settled_ids'".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::RunnerKind;

    #[test]
    fn decodes_fenced_json_with_surrounding_prose() {
        let raw = r#"
Here is my review:
```json
{
  "findings": [
    {
      "severity": "high",
      "impact": "high",
      "likelihood": "medium",
      "title": "Shell injection in custom runner",
      "body": "Using sh -c allows metacharacter execution.",
      "path": "crates/pruenzli-engine/src/proc.rs",
      "line": 22,
      "end_line": 28,
      "suggestion": "Use Command::new(program).args(args) directly.",
      "confidence": 0.95
    }
  ],
  "takeaways": ["Ensure argv-only spawning everywhere."],
  "hint_answers": [{"hint": "Check shell safety", "answer": "Found 1 shell invocation."}]
}
```
Done!
"#;
        let runner = RunnerSpec::built_in(RunnerKind::Claude, None);
        let decoded = decode_facet_response(raw, Facet::Security, &runner).expect("decode");
        assert_eq!(decoded.findings.len(), 1);
        assert_eq!(decoded.findings[0].severity, Severity::High);
        assert_eq!(decoded.findings[0].line, Some(22));
        assert_eq!(decoded.takeaways.len(), 1);
        assert_eq!(decoded.hint_answers.len(), 1);
    }

    #[test]
    fn safe_code_fence_exceeds_embedded_backticks() {
        assert_eq!(safe_code_fence("plain code"), "```");
        assert_eq!(safe_code_fence("contains ``` nested"), "````");
    }

    #[test]
    fn settled_json_round_trips() {
        let encoded = encode_settled_json(&["f-1".into(), "f-2".into()]);
        let decoded = decode_settled_json(&encoded).expect("decode");
        assert_eq!(decoded, vec!["f-1".to_string(), "f-2".to_string()]);
    }
}
