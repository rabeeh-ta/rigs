import { View, div } from "gpui-kit";
import { v_flex, h_flex } from "gpui-base";
import { server, exec, theme, toast } from "rigs";

// __TITLE__: a page inside each server. Edit this file and save: the page
// reloads by itself. The guide is AGENTS.md in the mods folder.
export default class Page extends View {
  init(_props, cx) {
    this.rows = [];
    this.error = null;
    this.loading = true;
    this.refresh(cx);
  }

  refresh(cx) {
    this.loading = true;
    cx.notify();
    cx.spawn(async (cx) => {
      try {
        // Read-only: disk use of the real filesystems.
        const r = await exec("df -hP -x tmpfs -x devtmpfs -x squashfs -x overlay 2>/dev/null | tail -n +2");
        if (r.code !== 0 && !r.stdout) throw new Error(r.stderr.trim() || `exit ${r.code}`);
        this.rows = r.stdout.trim().split("\n").filter(Boolean).map((l) => l.split(/\s+/));
        this.error = null;
      } catch (e) {
        this.error = String(e?.message ?? e);
      }
      this.loading = false;
      cx.notify();
    });
  }

  render(cx) {
    const t = theme();
    const s = server();
    const header = h_flex().gap(12).items_center().justify_between()
      .child(v_flex().gap(2)
        .child(div().text_size(18).font_semibold().text_color(t.foreground).child("__TITLE__"))
        .child(div().text_size(12).text_color(t.muted).child(`Disk use on ${s?.name ?? "this server"}`)))
      .child(div().id("refresh").px(12).h(28).flex().items_center().rounded(6)
        .border(1).border_color(t.border).bg(t.card).text_size(12).text_color(t.foreground)
        .hover((st) => st.bg(t.hover))
        .on_click((_e, cx) => { this.refresh(cx); toast("Refreshing"); })
        .child(this.loading ? "Loading…" : "Refresh"));

    const head = h_flex().px(12).h(30).items_center().gap(12).text_size(11).text_color(t.dim)
      .child(div().flex_1().child("MOUNT"))
      .child(div().w(80).child("SIZE"))
      .child(div().w(80).child("USED"))
      .child(div().w(160).child("USE"));

    const rows = this.rows.map((r, i) => {
      const pct = parseInt(r[4]) || 0;
      const color = pct >= 90 ? t.danger : pct >= 75 ? t.warning : t.success;
      return h_flex().id(`row-${i}`).px(12).h(34).items_center().gap(12)
        .border_t(1).border_color(t.subtleBorder).text_size(12.5).text_color(t.foreground)
        .hover((st) => st.bg(t.rowHover))
        .child(div().flex_1().truncate().child(r[5] ?? ""))
        .child(div().w(80).text_color(t.muted).child(r[1] ?? ""))
        .child(div().w(80).text_color(t.muted).child(r[2] ?? ""))
        .child(h_flex().w(160).gap(8).items_center()
          .child(div().w(100).h(6).rounded(3).bg(t.raised)
            .child(div().h(6).rounded(3).bg(color).w(Math.max(2, pct))))
          .child(div().text_size(11.5).text_color(t.muted).child(`${pct}%`)));
    });

    return v_flex().id("root").size_full().p(24).gap(16).bg(t.background).overflow_y_scrollbar()
      .child(header)
      .when(!!this.error, (d) => d.child(div().p(10).rounded(6).bg(t.card).border(1).border_color(t.danger)
        .text_size(12).text_color(t.danger).child(this.error)))
      .child(v_flex().rounded(8).border(1).border_color(t.border).bg(t.card).child(head).children(rows));
  }
}
