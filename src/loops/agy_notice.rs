//! Asks before a loop drives `agy` with a consumer Google login.
//!
//! Google's Antigravity FAQ says wrapping `agy` inside third-party agents or applications is not
//! supported under consumer plans, and accounts have been suspended for it. A loop run that
//! reaches `agy` (primary, fallback or escalate) therefore stops for an explicit yes, unless the
//! user turned the notice off with `agy_warning = false` in `loops.toml`.

use crate::loops::workflow::{Provider, Workflow};

pub const AGY_NOTICE: &str = "\
Este workflow usa o 'agy' (Google Antigravity) em pelo menos uma etapa.
Por que você está vendo isto: o FAQ do Antigravity diz que rodar o 'agy' dentro de agentes ou
aplicações de terceiros (como o tchelvis loop) não é suportado em planos de consumidor, e há
relatos de contas suspensas por esse uso. Detalhes:
  https://antigravity.google/docs/faq
  https://github.com/fabriciof807/Tchelvis-Supervisor/issues/1
Para não ver mais este aviso: agy_warning = false em ~/.config/tchelvis/loops.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgyGate {
    /// Nothing to ask: no `agy` stage, or the notice is turned off.
    Proceed,
    /// Show the notice and wait for y/n.
    Ask,
    /// `agy` is in use but nobody can answer (`--detach` or no terminal).
    Refuse,
}

/// True when any agent stage can run `agy`, as its primary model, a fallback or an escalation.
pub fn workflow_uses_agy(workflow: &Workflow) -> bool {
    workflow.stages.iter().any(|st| {
        st.primary_and_escalate_choices()
            .iter()
            .chain(st.fallback_choices())
            .any(|c| c.provider == Provider::Agy)
    })
}

pub fn agy_gate(uses_agy: bool, warning_enabled: bool, interactive: bool) -> AgyGate {
    match (uses_agy && warning_enabled, interactive) {
        (false, _) => AgyGate::Proceed,
        (true, true) => AgyGate::Ask,
        (true, false) => AgyGate::Refuse,
    }
}

pub fn is_yes(answer: &str) -> bool {
    matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes" | "s" | "sim"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::workflow::{CycleEscalation, ModelChoice, Stage};

    fn choice(provider: Provider) -> ModelChoice {
        ModelChoice {
            provider,
            model: None,
        }
    }

    fn stage(provider: Option<Provider>) -> Stage {
        Stage {
            id: "s".into(),
            role: "worker".into(),
            provider,
            model: None,
            command: None,
            checks: Vec::new(),
            gate_mode: crate::loops::workflow::GateMode::FailFast,
            expect_fail: false,
            timeout_secs: None,
            max_output_bytes: None,
            max_turns: None,
            max_tokens: None,
            max_cost_usd: None,
            gate_retries: 0,
            reads: Vec::new(),
            writes: None,
            edits: false,
            next: None,
            verdict_gate: false,
            on_pass: None,
            on_retry: None,
            on_fail: None,
            on_escalate: None,
            when: None,
            fallback: Vec::new(),
            escalate: Vec::new(),
            heavy: false,
            diff_only: false,
            autofix: Default::default(),
        }
    }

    fn workflow(stages: Vec<Stage>) -> Workflow {
        Workflow {
            name: "w".into(),
            description: String::new(),
            max_cycles: 1,
            max_turns: None,
            max_tokens: None,
            max_cost_usd: None,
            stage_timeout_secs: 1,
            stall_secs: 1,
            tool_stall_secs: 1,
            warn_stall_secs: None,
            max_duration_secs: 1,
            commit_on_pass: false,
            smoke_gates: Vec::new(),
            run_smoke: false,
            tool_timeout_cap_secs: None,
            tool_extension_slice_secs: None,
            stage_timeouts: std::collections::BTreeMap::new(),
            stages,
        }
    }

    #[test]
    fn detects_agy_as_primary_fallback_or_escalate() {
        assert!(workflow_uses_agy(&workflow(vec![stage(Some(
            Provider::Agy
        ))])));

        let mut fb = stage(Some(Provider::Claude));
        fb.fallback = vec![choice(Provider::Agy)];
        assert!(workflow_uses_agy(&workflow(vec![fb])));

        let mut esc = stage(Some(Provider::Claude));
        esc.escalate = vec![CycleEscalation {
            from_cycle: 2,
            choice: choice(Provider::Agy),
        }];
        assert!(workflow_uses_agy(&workflow(vec![esc])));
    }

    #[test]
    fn ignores_workflows_and_command_stages_without_agy() {
        let mut fb = stage(Some(Provider::Claude));
        fb.fallback = vec![choice(Provider::Opencode)];
        assert!(!workflow_uses_agy(&workflow(vec![
            fb,
            stage(Some(Provider::Pi))
        ])));

        // A command stage never runs an agent, whatever leftovers it carries.
        let mut cmd = stage(Some(Provider::Agy));
        cmd.command = Some("cargo test".into());
        cmd.fallback = vec![choice(Provider::Agy)];
        assert!(!workflow_uses_agy(&workflow(vec![cmd])));
    }

    #[test]
    fn gate_asks_refuses_or_proceeds() {
        assert_eq!(agy_gate(true, true, true), AgyGate::Ask);
        assert_eq!(agy_gate(true, true, false), AgyGate::Refuse);
        assert_eq!(agy_gate(true, false, true), AgyGate::Proceed);
        assert_eq!(agy_gate(true, false, false), AgyGate::Proceed);
        assert_eq!(agy_gate(false, true, true), AgyGate::Proceed);
        assert_eq!(agy_gate(false, true, false), AgyGate::Proceed);
    }

    #[test]
    fn only_explicit_yes_continues() {
        for yes in ["y", "Y", "yes", " sim\n", "s"] {
            assert!(is_yes(yes), "{yes:?}");
        }
        for no in ["", "\n", "n", "no", "nao", "yep", "ok"] {
            assert!(!is_yes(no), "{no:?}");
        }
    }
}
