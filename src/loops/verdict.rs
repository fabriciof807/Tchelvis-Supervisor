use crate::loops::state::sanitize_single_line;
use serde::{Deserialize, Serialize};
use std::fmt;

pub const MAX_SUMMARY_CHARS: usize = 140;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Confidence {
    #[default]
    High,
    Low,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Verdict {
    Pass,
    Retry,
    Escalate,
}

impl Verdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Retry => "RETRY",
            Self::Escalate => "ESCALATE",
        }
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub fn parse_verdict(text: &str) -> Option<Verdict> {
    let last = text.lines().rev().find(|l| !l.trim().is_empty())?;
    let cleaned: String = last
        .trim()
        .chars()
        .filter(|&c| c != '*' && c != '_' && c != '`')
        .collect();
    let (left, right) = cleaned.split_once(':')?;
    if !left.trim().eq_ignore_ascii_case("VERDICT") {
        return None;
    }
    match right.trim().to_ascii_uppercase().as_str() {
        "PASS" => Some(Verdict::Pass),
        "RETRY" => Some(Verdict::Retry),
        "ESCALATE" => Some(Verdict::Escalate),
        _ => None,
    }
}

fn is_confidence_line(line: &str) -> Option<Confidence> {
    let cleaned: String = line
        .trim()
        .chars()
        .filter(|&c| c != '*' && c != '_' && c != '`')
        .collect();
    let (left, right) = cleaned.split_once(':')?;
    if !left.trim().eq_ignore_ascii_case("CONFIDENCE") {
        return None;
    }
    match right.trim().to_ascii_uppercase().as_str() {
        "HIGH" => Some(Confidence::High),
        "LOW" => Some(Confidence::Low),
        _ => None,
    }
}

pub fn parse_confidence(text: &str) -> Confidence {
    let non_empty: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let Some(last) = non_empty.last() else {
        return Confidence::High;
    };
    if parse_verdict(last).is_none() || non_empty.len() < 2 {
        return Confidence::High;
    }
    is_confidence_line(non_empty[non_empty.len() - 2]).unwrap_or_default()
}

pub fn summary_line(text: &str) -> String {
    let non_empty: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if non_empty.is_empty() {
        return String::new();
    }
    let last_idx = non_empty.len() - 1;
    let target = if parse_verdict(non_empty[last_idx]).is_some() {
        if last_idx == 0 {
            return String::new();
        }
        let mut target_idx = last_idx - 1;
        if is_confidence_line(non_empty[target_idx]).is_some() {
            if target_idx == 0 {
                return String::new();
            }
            target_idx -= 1;
        }
        non_empty[target_idx]
    } else {
        non_empty[last_idx]
    };
    sanitize_single_line(target, Some(MAX_SUMMARY_CHARS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_verdict_cases() {
        assert_eq!(parse_verdict("VERDICT: PASS"), Some(Verdict::Pass));
        assert_eq!(parse_verdict(" **VERDICT: RETRY** "), Some(Verdict::Retry));
        assert_eq!(
            parse_verdict(" **VERDICT: ESCALATE** "),
            Some(Verdict::Escalate)
        );
        assert_eq!(parse_verdict("`verdict: pass`"), Some(Verdict::Pass));
        assert_eq!(
            parse_verdict("`verdict: escalate`"),
            Some(Verdict::Escalate)
        );
        assert_eq!(
            parse_verdict("Tudo conferido.\nVERDICT: PASS\n\n   \n"),
            Some(Verdict::Pass)
        );

        assert_eq!(parse_verdict("VERDICT: PASS\nMais uma linha"), None);
        assert_eq!(parse_verdict("VERDICT: MAYBE"), None);
        assert_eq!(parse_verdict("VERDICT: PASS RETRY"), None);
        assert_eq!(parse_verdict(""), None);
        assert_eq!(parse_verdict("   \n\t\n "), None);
    }

    #[test]
    fn parse_confidence_reads_line_immediately_above_verdict_and_defaults_high() {
        assert_eq!(
            parse_confidence("Resumo ok\nCONFIDENCE: LOW\nVERDICT: PASS\n"),
            Confidence::Low
        );
        assert_eq!(
            parse_confidence("Resumo ok\n**confidence: low**\n`VERDICT: PASS`"),
            Confidence::Low
        );
        assert_eq!(
            parse_confidence("CONFIDENCE: LOW\nOutra linha\nVERDICT: PASS"),
            Confidence::High
        );
        assert_eq!(
            parse_confidence("Resumo ok\nCONFIDENCE: MAYBE\nVERDICT: PASS"),
            Confidence::High
        );
        assert_eq!(
            parse_confidence("Resumo ok\nVERDICT: PASS"),
            Confidence::High
        );
    }

    #[test]
    fn summary_line_skips_confidence_line_above_verdict() {
        assert_eq!(
            summary_line("Detalhes\nFluxo validado\nCONFIDENCE: LOW\nVERDICT: PASS\n"),
            "Fluxo validado"
        );
        assert_eq!(summary_line("CONFIDENCE: HIGH\nVERDICT: PASS\n"), "");
    }

    #[test]
    fn summary_line_extracts_and_sanitizes_before_verdict() {
        let text = "Detalhes\n\x1b[32mResumo\tcom   controle\x1b[0m\n\nVERDICT: PASS\n\n";
        let line = summary_line(text);
        assert_eq!(line, "Resumo com   controle");

        let esc = "Spec ambígua\nVERDICT: ESCALATE\n";
        assert_eq!(summary_line(esc), "Spec ambígua");

        let long = format!("{}\nVERDICT: RETRY\n", "x".repeat(300));
        let truncated = summary_line(&long);
        assert_eq!(truncated.chars().count(), 140);

        assert_eq!(summary_line("VERDICT: PASS"), "");
    }
}
