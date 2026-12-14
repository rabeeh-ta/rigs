import { View, div } from "gpui-kit";
import { v_flex, h_flex } from "gpui-base";
import { servers, exec, theme } from "rigs";

// __TITLE__: a page under Workspace. Edit this file and save: the page
// reloads by itself. The guide is AGENTS.md in the mods folder.
export default class Page extends View {
  init(_props, cx) {
    this.uptime = {};
  }

  check(s, cx) {
    this.uptime[s.id] = "…";
    cx.notify();
    cx.spawn(async (cx) => {
      try {
        const r = await exec("uptime -p", { server: s.id, timeout: 20000 });
        this.uptime[s.id] = (r.stdout || r.stderr).trim();
      } catch (e) {
        this.uptime[s.id] = String(e?.message ?? e);
      }
      cx.notify();
    });
  }

  render(cx) {
    const t = theme();
    const list = servers().map((s) =>
      h_flex().id(`srv-${s.id}`).px(12).h(40).gap(12).items_center()
        .border_t(1).border_color(t.subtleBorder).text_size(13)
        .hover((st) => st.bg(t.rowHover))
        .on_click((_e, cx) => this.check(s, cx))
        .child(div().w(8).h(8).rounded(4).bg(s.connected ? t.success : t.idle))
        .child(div().w(180).truncate().text_color(t.foreground).child(s.name))
        .child(div().flex_1().truncate().text_color(t.muted).child(this.uptime[s.id] ?? "Click to check uptime")));
    return v_flex().size_full().p(24).gap(16).bg(t.background).overflow_y_scrollbar()
      .child(v_flex().gap(2)
        .child(div().text_size(18).font_semibold().text_color(t.foreground).child("__TITLE__"))
        .child(div().text_size(12).text_color(t.muted).child("Your servers. Click one to run `uptime` on it.")))
      .child(v_flex().rounded(8).border(1).border_color(t.border).bg(t.card).children(list));
  }
}
