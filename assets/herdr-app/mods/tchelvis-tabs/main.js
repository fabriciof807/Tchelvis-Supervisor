import { View, div, svg, image } from "gpui-kit";
import { h_flex, ScrollHandle } from "gpui-base";
import { spaces, panes, run, openOverlay, theme, window, shared, layout, settings } from "herdr";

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
    const iconEl = prog?.icon
      ? prog.icon.endsWith(".svg")
        ? svg(prog.icon).size(13).flex_none().text_color(active ? t.foreground : t.muted)
        : image(prog.icon).w(13).h(13).flex_none()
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
      .when(active, (el) =>
        el.child(
          div()
            .id(`tab-close-${tab.id ?? i}`)
            .px(4)
            .rounded(4)
            .text_size(11)
            .text_color(t.dim)
            .hover((s) => s.text_color(t.foreground).bg(t.border))
            .on_click((e) => {
              e?.stop_propagation?.();
              run("tab.close", { tab: tab.id });
            })
            .child("×")
        )
      )
      .on_click(() => run("tab.focus", { tab: tab.id }));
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
    const w = window?.();
    const activeSpace = spaces().find((s) => s.active);
    const tabs = activeSpace?.tabs ?? [];
    const allPanes = panes() ?? [];
    const paneById = new Map(allPanes.map((p) => [p.id, p]));
    const padLeft = this.lightsPadding();
    const showWinButtons = w?.platform !== "macos";

    const items = tabs.map((tab) => {
      const leadId = tab.active_pane ?? tab.panes?.[0] ?? null;
      const lead = leadId ? paneById.get(leadId) ?? null : null;
      return { tab, lead };
    });

    const winBtn = (id, iconPath, action) =>
      div()
        .id(id)
        .w(28)
        .h(26)
        .flex()
        .items_center()
        .justify_center()
        .rounded(5)
        .cursor_pointer()
        .hover((s) => s.bg(t.surface))
        .on_click(() => run(action))
        .child(svg(iconPath).size(12).text_color(t.muted));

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
      )
      .when(showWinButtons, (el) =>
        el.child(
          h_flex()
            .gap(2)
            .items_center()
            .flex_none()
            .child(winBtn("minimize", "mods/tabs/win-min.svg", "window.minimize"))
            .child(
              winBtn(
                "maximize",
                w?.maximized ? "mods/tabs/win-restore.svg" : "mods/tabs/win-max.svg",
                "window.maximize"
              )
            )
            .child(winBtn("close-window", "mods/tabs/win-close.svg", "window.close"))
        )
      );
  }
}
