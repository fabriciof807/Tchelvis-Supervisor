import { View, div, svg, image } from "gpui-kit";
import { h_flex, ScrollHandle } from "gpui-base";
import { spaces, panes, terminals, agents, shared, run, theme, window, layout } from "herdr";

export function paneKey(p) {
  return p?.pane ?? p?.id ?? null;
}

export function paneIdFrom(v) {
  if (typeof v === "string") return v.trim() ? v : null;
  if (v && typeof v === "object") {
    const id = v.pane ?? v.id ?? null;
    return typeof id === "string" && id.trim() ? id : null;
  }
  return null;
}

function extractAttachFromTokens(tokens) {
  if (!Array.isArray(tokens) || tokens.length === 0) return null;
  const cmdBase = String(tokens[0] ?? "").trim().split("/").pop();
  if (cmdBase === "sh" || cmdBase === "bash" || cmdBase === "zsh") {
    for (let i = 1; i < tokens.length - 1; i += 1) {
      if (tokens[i] === "-c" || tokens[i] === "-lc") {
        const inner = extractAttachFromString(tokens[i + 1]);
        if (inner) return inner;
      }
    }
    return null;
  }
  if (cmdBase !== "hc" && cmdBase !== "herdr-core") return null;
  let attachIdx = -1;
  for (let i = 1; i < tokens.length; i += 1) {
    const tok = String(tokens[i] ?? "").trim();
    if (tok === "--") break;
    if (tok === "attach") {
      attachIdx = i;
      break;
    }
  }
  if (attachIdx < 0) return null;
  for (let i = attachIdx + 1; i < tokens.length; i += 1) {
    const tok = String(tokens[i] ?? "").trim().replace(/^["']|["']$/g, "");
    if (!tok || tok === "--" || tok.startsWith("-")) continue;
    return tok;
  }
  return null;
}

function extractAttachFromString(str) {
  if (typeof str !== "string") return null;
  const trimmed = str.trim();
  if (!trimmed) return null;
  const parts = trimmed.split(/\s+/);
  for (let i = 0; i < parts.length; i += 1) {
    const base = parts[i].replace(/^["']|["']$/g, "").split("/").pop();
    if (base === "hc" || base === "herdr-core") {
      const target = extractAttachFromTokens(parts.slice(i));
      if (target) return target;
    }
  }
  return null;
}

export function extractAttachTarget(term) {
  if (!term) return null;
  const candidates = [
    term?.foreground?.argv,
    term?.argv,
    term?.command,
    term?.foreground?.command,
    term?.title,
  ];
  for (const c of candidates) {
    const found = Array.isArray(c)
      ? extractAttachFromTokens(c)
      : extractAttachFromString(c);
    if (found) return found;
  }
  return null;
}

export function knownAgentGlyph(name) {
  const key = String(name ?? "").trim().toLowerCase();
  const compact = key.replace(/[_-]+/g, "");
  if (key.includes("claude")) return "✦";
  if (key.includes("codex")) return "◎";
  if (key === "pi" || key.includes("π")) return "π";
  if (compact.includes("opencode")) return "</>";
  if (key.includes("antigravity") || key.includes("agy")) return "✧";
  return null;
}

function findPaneForTab(panesList, tab, activeSpace) {
  if (tab?.id != null && tab.id !== "") {
    const byTabId = panesList.filter((p) => p?.tab === tab.id || p?.tab_id === tab.id);
    if (byTabId.length > 0) {
      return byTabId.find((p) => p.active) ?? byTabId[0];
    }
  }
  if (tab?.name) {
    const byTabName = panesList.filter(
      (p) =>
        (!activeSpace?.id || !p?.space || p.space === activeSpace.id) &&
        p?.tab_name === tab.name
    );
    if (byTabName.length > 0) {
      return byTabName.find((p) => p.active) ?? byTabName[0];
    }
  }
  return null;
}

function findAgentForTab(agentsList, tab, activeSpace) {
  const spaceMatches = (a) =>
    !activeSpace?.name || !a?.space_name || a.space_name === activeSpace.name;
  if (tab?.id != null && tab.id !== "") {
    const byId = agentsList.find(
      (a) => spaceMatches(a) && (a?.tab === tab.id || a?.tab_id === tab.id)
    );
    if (byId) return byId;
  }
  if (tab?.name) {
    const byName = agentsList.find(
      (a) => spaceMatches(a) && a?.tab_name === tab.name
    );
    if (byName) return byName;
  }
  return null;
}

function findTermForTab(termsList, tab, activeSpace) {
  if (activeSpace?.name && tab?.name) {
    const expectedWhere = `${activeSpace.name} / ${tab.name}`;
    const byWhere = termsList.find((t) => t?.where === expectedWhere);
    if (byWhere) return byWhere;
  }
  if (tab?.name) {
    return termsList.find((t) => t?.name === tab.name) ?? null;
  }
  return null;
}

function findPaneByTerminal(panesList, termsList, address, name = null) {
  if (!address && !name) return null;
  if (address) {
    const direct = panesList.find((p) => p?.terminal === address);
    if (direct) return direct;
  }
  const matchesTarget = (target) => {
    if (!target) return false;
    const shortTarget = target.includes("/") ? target.split("/").pop() : target;
    return (
      (Boolean(address) && (target === address || shortTarget === address)) ||
      (Boolean(name) && (target === name || shortTarget === name))
    );
  };
  const wrapperAddrs = new Set(
    termsList
      .filter((t) => matchesTarget(extractAttachTarget(t)))
      .map((t) => t?.address)
      .filter(Boolean)
  );
  if (wrapperAddrs.size > 0) {
    const wrapped = panesList.find((p) => wrapperAddrs.has(p?.terminal));
    if (wrapped) return wrapped;
  }
  return null;
}

function derefAttachTarget(term, termsList, agentsList) {
  const attachTarget = extractAttachTarget(term);
  if (!attachTarget) return { attachTarget: null, shortTarget: null, targetTerm: null };
  const shortTarget = attachTarget.includes("/") ? attachTarget.split("/").pop() : attachTarget;
  const matches = (v) => v === attachTarget || v === shortTarget;
  let targetTerm =
    termsList.find((t) => matches(t?.address) || matches(t?.name)) ?? null;
  if (!targetTerm) {
    const attachedAgent = agentsList.find((a) => matches(a?.address) || matches(a?.name));
    if (attachedAgent?.address) {
      targetTerm = termsList.find((t) => t?.address === attachedAgent.address) ?? null;
    }
  }
  return { attachTarget, shortTarget, targetTerm };
}

function resolveProgramName(candidates) {
  let firstNonEmpty = null;
  for (const raw of candidates) {
    if (typeof raw !== "string") continue;
    const trimmed = raw.trim();
    if (!trimmed) continue;
    if (firstNonEmpty === null) firstNonEmpty = raw;
    if (knownAgentGlyph(trimmed)) return raw;
  }
  return firstNonEmpty;
}

export function resolveTabLead(
  tab,
  allPanes,
  allTerms,
  allAgents = [],
  activeSpace = null,
  cockpitSnap = null
) {
  const panesList = Array.isArray(allPanes) ? allPanes : [];
  const termsList = Array.isArray(allTerms) ? allTerms : [];
  const agentsList = Array.isArray(allAgents) ? allAgents : [];
  const snapAgents = Array.isArray(cockpitSnap?.agents) ? cockpitSnap.agents : [];

  const directSource = [tab?.active_pane, tab?.pane, tab?.panes?.[0]].find(
    (v) => paneIdFrom(v) !== null
  );
  let paneId = paneIdFrom(directSource);
  let pane = paneId
    ? panesList.find((p) => paneKey(p) === paneId) ??
      (directSource && typeof directSource === "object" ? directSource : null)
    : null;

  let agentFromTab = null;
  let termFromTab = null;

  if (!paneId) {
    pane = findPaneForTab(panesList, tab, activeSpace);
    paneId = paneKey(pane);
  }

  if (!pane) {
    agentFromTab = findAgentForTab(agentsList, tab, activeSpace);
    if (agentFromTab) {
      const agentPaneId = paneIdFrom(agentFromTab.pane);
      if (agentPaneId) {
        pane = panesList.find((p) => paneKey(p) === agentPaneId) ?? null;
      }
      if (!pane && agentFromTab.address) {
        pane = findPaneByTerminal(
          panesList,
          termsList,
          agentFromTab.address,
          agentFromTab.name ?? tab?.name
        );
      }
      paneId = paneKey(pane);
    }
  }

  if (!pane) {
    termFromTab = findTermForTab(termsList, tab, activeSpace);
    if (termFromTab?.address) {
      pane = findPaneByTerminal(
        panesList,
        termsList,
        termFromTab.address,
        termFromTab.name ?? tab?.name
      );
      paneId = paneKey(pane);
    }
  }

  const term = pane?.terminal
    ? termsList.find((t) => t?.address === pane.terminal) ?? null
    : agentFromTab?.address
      ? termsList.find((t) => t?.address === agentFromTab.address) ?? null
      : termFromTab ?? null;

  const { attachTarget, shortTarget, targetTerm } = derefAttachTarget(term, termsList, agentsList);

  const agent =
    (targetTerm?.address && agentsList.find((a) => a?.address === targetTerm.address)) ||
    (attachTarget &&
      agentsList.find(
        (a) =>
          a?.address === attachTarget ||
          a?.address === shortTarget ||
          a?.name === attachTarget ||
          a?.name === shortTarget
      )) ||
    (term?.address && agentsList.find((a) => a?.address === term.address)) ||
    (paneId && agentsList.find((a) => paneIdFrom(a?.pane) === paneId)) ||
    agentFromTab ||
    findAgentForTab(agentsList, tab, activeSpace) ||
    null;

  const snapAddrs = [
    targetTerm?.address,
    agent?.address,
    term?.address,
    pane?.terminal,
    shortTarget,
    attachTarget,
  ].filter(Boolean);
  let snapAgent = null;
  for (const addr of snapAddrs) {
    snapAgent = snapAgents.find((s) => s?.address === addr) ?? null;
    if (snapAgent) break;
  }

  const rawProg =
    pane?.program ?? agent?.program ?? targetTerm?.program ?? term?.program ?? null;
  const program =
    typeof rawProg === "string"
      ? rawProg.trim()
        ? { name: rawProg }
        : null
      : rawProg ?? null;

  const fgName = (fg) => (typeof fg === "string" ? fg : fg?.name);
  const programName = resolveProgramName([
    program?.name,
    program?.key,
    typeof agent?.program === "string" ? agent.program : agent?.program?.name,
    agent?.agent,
    targetTerm?.labels?.["cockpit.agent"],
    term?.labels?.["cockpit.agent"],
    targetTerm?.agent,
    term?.agent,
    fgName(targetTerm?.foreground),
    fgName(term?.foreground),
    snapAgent?.agent_kind,
    pane?.title,
    tab?.name,
  ]);

  const agentAddress =
    agent?.address ?? targetTerm?.address ?? term?.address ?? pane?.terminal ?? null;

  return { paneId, pane, program, programName, agentAddress };
}

export function focusTabTarget(item, runFn) {
  if (typeof runFn !== "function") return;
  if (item?.paneId) {
    runFn("pane.focus", { pane: item.paneId });
  } else if (item?.agentAddress) {
    runFn("agent.focus", { terminal: item.agentAddress });
  } else if (item?.tab?.id) {
    runFn("tab.select", { tab: item.tab.id });
  }
}

function find(node, id) {
  if (node?.id === id) return node;
  for (const child of node?.children ?? []) {
    const found = find(child, id);
    if (found) return found;
  }
  return null;
}

const clean = (s) => (s ?? "").replace(/^[^\p{L}\p{N}\p{Ps}\p{Pi}]+/u, "").replace(/^\[ [!.] \] /, "").trim();

function label(tab, lead) {
  const prog = lead?.program?.name;
  const base = tab.named ? tab.name : prog ?? "Terminal";
  if (!lead?.program?.agent) return base;
  const live = clean(lead.title);
  const path = /^[~/]|^[A-Za-z]:\\/.test((lead.title ?? "").replace(/^[^\p{L}\p{N}~/]+/u, ""));
  const telling = live && live !== lead.terminal && live !== prog && !path && !live.includes("@") && live.toLowerCase() !== lead.program.key;
  return (tab.name === prog || !tab.named) && telling ? live : base;
}

export default class TchelvisTabsMod extends View {
  init() {
    this.scroll = ScrollHandle?.new?.() ?? null;
    this.space = spaces().find((s) => s.active)?.id ?? null;
  }

  syncPanel() {
    const active = spaces().find((s) => s.active)?.id ?? null;
    if (active && active !== this.space) {
      this.space = active;
    }
  }

  wheel(e) {
    if (!this.scroll?.offset || !this.scroll?.set_offset) return;
    const dx = Number(e?.delta?.x ?? 0);
    const dy = Number(e?.delta?.y ?? 0);
    const delta = Math.abs(dx) >= Math.abs(dy) ? dx : dy;
    if (!delta) return;
    const cur = this.scroll.offset();
    const x = Math.min(0, (cur?.x ?? 0) + delta);
    this.scroll.set_offset({ x, y: cur?.y ?? 0 });
  }

  lightsPadding() {
    const w = window?.();
    const root = layout?.();
    const sidebar = find(root, "sidebar");
    if (w?.platform === "macos" && (!sidebar || sidebar.hidden)) {
      const tl = root?.traffic_lights;
      return Array.isArray(tl) ? (tl[0] ?? 12) + 64 : 76;
    }
    return 0;
  }

  item(c, i) {
    const t = theme();
    const { tab, lead } = c;
    const active = Boolean(tab.active);
    const prog = lead?.program;
    const glyph = !prog?.icon ? knownAgentGlyph(c.programName ?? tab.name) : null;
    const iconEl = prog?.icon
      ? prog.icon.endsWith(".svg") || prog.tint
        ? svg(prog.icon).size(13).flex_none().text_color(active ? t.foreground : t.muted)
        : image(prog.icon).w(13).h(13).flex_none()
      : glyph
        ? div().text_size(11.5).text_color(active ? t.foreground : t.muted).flex_none().child(glyph)
        : div().text_size(11).text_color(active ? t.foreground : t.muted).child(">_");

    return h_flex()
      .id(`tab-${tab.id ?? i}`)
      .h(28)
      .px(10)
      .gap(6)
      .items_center()
      .rounded(6)
      .border(1)
      .border_color(active ? t.border : "#00000000")
      .bg(active ? t.surface : "#00000000")
      .text_color(active ? t.foreground : t.muted)
      .text_size(12)
      .cursor_pointer()
      .when(!active, (el) => el.hover((s) => s.text_color(t.foreground)))
      .child(iconEl)
      .child(
        div()
          .max_w(180)
          .overflow_hidden()
          .whitespace_nowrap()
          .text_ellipsis()
          .child(label(tab, lead))
      )
      .on_click(() => {
        focusTabTarget(c, run);
      });
  }

  panelButton(id, title, iconPath) {
    const t = theme();
    const root = layout();
    const p = find(root, "panel");
    const body = find(root, "panel-body");
    const on = Boolean(p && !p.hidden && body?.active === id);

    return h_flex()
      .id(`panel-btn-${id}`)
      .h(26)
      .px(8)
      .gap(5)
      .items_center()
      .rounded(6)
      .border(1)
      .border_color(on ? t.accent : "#00000000")
      .bg(on ? t.surface : "#00000000")
      .text_color(on ? t.foreground : t.muted)
      .text_size(11.5)
      .cursor_pointer()
      .when(!on, (el) => el.hover((s) => s.bg(t.surface).text_color(t.foreground)))
      .when(Boolean(iconPath), (el) =>
        el.child(svg(iconPath).size(12).flex_none().text_color(on ? t.foreground : t.muted))
      )
      .child(title)
      .on_click(() => {
        if (on) {
          run("layout.hide", { id: "panel" });
          return;
        }
        const inspector = find(layout(), "tchelvis-inspector");
        if (inspector && !inspector.hidden) run("layout.hide", { id: "tchelvis-inspector" });
        run("layout.select", { stack: "panel-body", child: id });
        run("layout.show", { id: "panel" });
      });
  }

  render() {
    this.syncPanel();
    const t = theme();
    const activeSpace = spaces().find((s) => s.active);
    const tabs = activeSpace?.tabs ?? [];
    const allPanes = panes() ?? [];
    const allTerms = terminals() ?? [];
    const allAgents = agents() ?? [];
    const cockpitSnap = shared("cockpit.snapshot");
    const padLeft = this.lightsPadding();

    const items = tabs.map((tab) => {
      const resolved = resolveTabLead(
        tab,
        allPanes,
        allTerms,
        allAgents,
        activeSpace,
        cockpitSnap
      );
      return {
        tab,
        lead: resolved.pane
          ? { ...resolved.pane, program: resolved.program }
          : resolved.program
            ? { program: resolved.program }
            : null,
        paneId: resolved.paneId,
        programName: resolved.programName,
        agentAddress: resolved.agentAddress,
      };
    });

    return h_flex()
      .id("tchelvis-tabs-bar")
      .w_full()
      .h_full()
      .pl(padLeft + 8)
      .pr(8)
      .gap(6)
      .items_center()
      .bg(t.chrome ?? t.background)
      .border_b(1)
      .border_color(t.border)
      .child(
        h_flex()
          .id("tabs-strip")
          .flex_1()
          .min_w(0)
          .gap(4)
          .items_center()
          .overflow_x_scroll()
          .when(Boolean(this.scroll), (el) => el.track_scroll(this.scroll))
          .on_scroll_wheel((e) => this.wheel(e))
          .children(items.map((c, i) => this.item(c, i)))
      )
      .child(
        h_flex()
          .gap(4)
          .items_center()
          .flex_none()
          .child(
            div()
              .id("tab-new")
              .w(26)
              .h(26)
              .flex()
              .items_center()
              .justify_center()
              .rounded(6)
              .text_color(t.muted)
              .text_size(14)
              .cursor_pointer()
              .hover((s) => s.bg(t.surface).text_color(t.foreground))
              .on_click(() => run("tab.new", {}))
              .child("+")
          )
          .child(this.panelButton("files", "Files"))
          .child(this.panelButton("changes", "Changes"))
      );
  }
}
