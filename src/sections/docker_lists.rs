//! Docker: the Images, Volumes and Networks tabs and their actions.

use super::*;

impl DockerView {
    fn list_toolbar(&self, t: &Theme, extra: Option<AnyElement>, buttons: Vec<AnyElement>) -> Div {
        h_flex()
            .gap(px(10.))
            .items_center()
            .child(div().w(px(240.)).child(ui::text_field(t, "l-search", &self.list_query)))
            .when_some(extra, |d, e| d.child(e))
            .child(div().flex_1())
            .children(buttons)
    }

    fn list_state(&self, t: &Theme, tab: Tab, noun: &str, cx: &mut Context<Self>) -> Option<AnyElement> {
        if let (Some(e), false) = (self.list_error.get(&tab), self.lists_loaded.contains(&tab)) {
            return Some(
                ui::empty_state(t, "triangle-alert", format!("Could not read the {noun}."), e.clone(), vec![ui::button("l-retry", "Try again").icon("refresh-cw").on_click(cx.listener(|v, _, _, cx| v.refresh_now(cx))).render(t).into_any_element()])
                    .into_any_element(),
            );
        }
        if !self.lists_loaded.contains(&tab) {
            return Some(v_flex().gap(px(8.)).children((0..4).map(|_| ui::skeleton(t, relative(1.).into(), 38.))).into_any_element());
        }
        None
    }

    fn refresh_btn(&self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        ui::icon_button(t, "l-refresh", "refresh-cw", "Refresh", |_, _, _| {}).on_click(cx.listener(|v, _, _, cx| v.refresh_now(cx))).into_any_element()
    }

    fn no_match(&self, t: &Theme, noun: &str, cx: &mut Context<Self>) -> AnyElement {
        ui::empty_state(t, "search", format!("No {noun} match “{}”.", self.lq), "", vec![ui::button("l-clear", "Clear search").on_click(cx.listener(|v, _, window, cx| {
            v.lq.clear();
            v.image_filter = "all";
            v.list_query.update(cx, |s, cx| s.set_value("", window, cx));
            cx.notify();
        })).render(t).into_any_element()])
        .into_any_element()
    }

    // ---------------------------------------------------------------- images

    fn image_users(&self, img: &Image) -> Vec<String> {
        self.containers.iter().filter(|c| self.slim.get(&c.name).is_some_and(|s| s.image_id == img.id)).map(|c| c.name.clone()).collect()
    }

    pub(super) fn render_images(&mut self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let weak = cx.entity().downgrade();
        let filter = ui::segmented(t, "ifilter", &[("all", "All"), ("used", "In use"), ("unused", "Unused"), ("untagged", "Untagged")], &self.image_filter, move |f, _, cx| {
            let _ = weak.update(cx, |v, cx| {
                v.image_filter = f;
                cx.notify();
            });
        });
        let size = self.df.as_ref().map(|d| ui::bytes(d.images.size)).unwrap_or_default();
        let toolbar = self.list_toolbar(
            t,
            Some(filter.into_any_element()),
            vec![
                div().text_size(px(12.)).text_color(t.muted).child(format!("{} · {size} on disk", plural(self.images.len(), "image", "images"))).into_any_element(),
                ui::button("rm-unused", "Remove unused").icon("eraser").on_click(cx.listener(|v, _, window, cx| v.open_prune(PruneKind::Images, window, cx))).render(t).into_any_element(),
                ui::primary("pull", "Pull image").icon("download").on_click(cx.listener(|v, _, window, cx| v.open_pull(window, cx))).render(t).into_any_element(),
                self.refresh_btn(t, cx),
            ],
        );
        if let Some(s) = self.list_state(t, Tab::Images, "images", cx) {
            return v_flex().gap(px(10.)).child(toolbar).child(s).into_any_element();
        }
        if self.images.is_empty() {
            return v_flex().gap(px(10.)).child(toolbar).child(ui::empty_state(t, "layers", "This server has no images.", "Pull an image, or run a container and Docker pulls its image.", vec![])).into_any_element();
        }
        let rows_data: Vec<(Image, Vec<String>)> = self
            .images
            .iter()
            .map(|i| (i.clone(), self.image_users(i)))
            .filter(|(i, users)| {
                let used = !users.is_empty() || i.containers.is_some_and(|n| n > 0);
                match self.image_filter {
                    "used" => used,
                    "unused" => !used,
                    "untagged" => i.untagged(),
                    _ => true,
                }
            })
            .filter(|(i, _)| self.lq.is_empty() || i.reference().to_lowercase().contains(&self.lq) || i.short().starts_with(&self.lq))
            .collect();
        if rows_data.is_empty() {
            return v_flex().gap(px(10.)).child(toolbar).child(self.no_match(t, "images", cx)).into_any_element();
        }
        let header = h_flex()
            .px(px(14.))
            .py(px(8.))
            .gap(px(10.))
            .child(div().flex_1().min_w(px(160.)).child(ui::th(t, "REPOSITORY")))
            .child(div().w(px(110.)).child(ui::th(t, "TAG")))
            .child(div().w(px(104.)).child(ui::th(t, "IMAGE ID")))
            .child(div().w(px(76.)).child(ui::th(t, "SIZE")))
            .child(div().w(px(110.)).child(ui::th(t, "CREATED")))
            .child(div().w(px(130.)).child(ui::th(t, "IN USE")))
            .child(div().w(px(64.)))
            .into_any_element();
        let mut rows = vec![header];
        for (img, users) in rows_data {
            let used = !users.is_empty() || img.containers.is_some_and(|n| n > 0);
            let key = img.key();
            let busy = self.busy.contains(&format!("img:{key}"));
            let used_label = if users.is_empty() {
                if used { "yes".to_owned() } else { "unused".to_owned() }
            } else {
                users.join(", ")
            };
            let tags = self.images.iter().filter(|i| i.id == img.id && i.tag.is_some()).count();
            let weak = cx.entity().downgrade();
            let mut items: MenuItems = vec![];
            let (id_c, ref_c) = (img.id.clone(), img.reference());
            items.push(("hash", "Copy ID".into(), false, Rc::new(move |_, cx: &mut App| copy(cx, id_c.clone(), "ID"))));
            if img.tag.is_some() {
                items.push(("copy", "Copy name".into(), false, Rc::new(move |_, cx: &mut App| copy(cx, ref_c.clone(), "Name"))));
            }
            if img.tag.is_some() && tags > 1 {
                let (w, im) = (weak.clone(), img.clone());
                items.push(("x", "Remove tag…".into(), false, Rc::new(move |window: &mut Window, cx: &mut App| {
                    let im = im.clone();
                    let _ = w.update(cx, |v, cx| v.confirm_untag(im, window, cx));
                })));
            }
            let (w, im) = (weak.clone(), img.clone());
            items.push(("trash-2", "Delete image…".into(), true, Rc::new(move |window: &mut Window, cx: &mut App| {
                let im = im.clone();
                let _ = w.update(cx, |v, cx| v.confirm_delete_image(im, window, cx));
            })));
            let tt = t.clone();
            rows.push(
                h_flex()
                    .px(px(14.))
                    .py(px(7.))
                    .gap(px(10.))
                    .items_center()
                    .child(div().flex_1().min_w(px(160.)).truncate().text_size(px(12.5)).font_weight(FontWeight::MEDIUM).text_color(if img.repo.is_some() { t.foreground } else { t.dim }).child(img.repo.clone().unwrap_or("<none>".into())))
                    .child(div().w(px(110.)).truncate().text_size(px(12.)).font_family(MONO).text_color(if img.tag.is_some() { t.foreground } else { t.dim }).child(img.tag.clone().unwrap_or("<none>".into())))
                    .child(div().w(px(104.)).text_size(px(11.5)).font_family(MONO).text_color(t.muted).child(img.short()))
                    .child(div().w(px(76.)).text_size(px(12.)).font_family(MONO).child(img.size_text.clone()))
                    .child(div().w(px(110.)).truncate().text_size(px(12.)).text_color(t.muted).child(img.created_since.clone()))
                    .child(div().w(px(130.)).flex().child(if used { ui::pill(t, used_label, Tone::Success).max_w(px(128.)).truncate() } else { ui::pill(t, used_label, Tone::Muted) }))
                    .child(h_flex().w(px(64.)).justify_end().child(if busy {
                        ui::spinner(SharedString::from(format!("ib-{key}")), 12., t.dim).into_any_element()
                    } else {
                        ui::menu(t, format!("imenu-{key}"), move |open| ui::icon_trigger(&tt, "ellipsis", open).into_any_element(), items).into_any_element()
                    }))
                    .into_any_element(),
            );
        }
        v_flex().gap(px(10.)).child(toolbar).child(ui::card(t, rows)).into_any_element()
    }

    fn confirm_delete_image(&mut self, img: Image, window: &mut Window, cx: &mut Context<Self>) {
        let users = self.image_users(&img);
        let others: Vec<String> = self.images.iter().filter(|i| i.id == img.id && i.key() != img.key() && i.tag.is_some()).map(|i| i.reference()).collect();
        let mut lines = vec![if img.untagged() {
            format!("Delete the untagged image {}? You cannot pull it again.", img.short())
        } else if img.tag.is_none() {
            format!("Delete {}? You must pull it again by its digest to use it.", img.key())
        } else {
            format!("Delete {}? You must pull or build the image again to use it.", img.reference())
        }];
        if !others.is_empty() {
            lines.push(format!("This deletes the image with all its tags: {}.", others.join(", ")));
        }
        if !users.is_empty() {
            lines.push(format!("Containers use this image: {}. Docker refuses to delete it while they exist.", users.join(", ")));
        }
        let weak = cx.entity().downgrade();
        let spec = AskSpec { title: "Delete image".into(), lines, detail: Some(img.id.clone()), check: None, typed: None, confirm: "Delete".into(), danger: true };
        ask(window, cx, spec, move |_, _, cx| {
            let img = img.clone();
            let _ = weak.update(cx, |v, cx| v.delete_image(img, None, cx));
        });
    }

    fn confirm_untag(&mut self, img: Image, window: &mut Window, cx: &mut Context<Self>) {
        let others: Vec<String> = self.images.iter().filter(|i| i.id == img.id && i.key() != img.key() && i.tag.is_some()).map(|i| i.reference()).collect();
        let weak = cx.entity().downgrade();
        let spec = AskSpec {
            title: format!("Remove the tag {}?", img.reference()),
            lines: vec![format!("The image stays with its other tags: {}.", others.join(", "))],
            detail: None,
            check: Some(CheckOpt { label: format!("Also remove the other {} and the image", plural(others.len(), "tag", "tags")), items: vec![], warn: "You must pull or build the image again to use it.".into() }),
            typed: None,
            confirm: "Remove".into(),
            danger: true,
        };
        ask(window, cx, spec, move |all, _, cx| {
            let img = img.clone();
            let _ = weak.update(cx, |v, cx| {
                if all {
                    v.delete_image(img, None, cx)
                } else {
                    let r = vec![img.reference()];
                    v.delete_image(img, Some(r), cx)
                }
            });
        });
    }

    fn delete_image(&mut self, img: Image, refs: Option<Vec<String>>, cx: &mut Context<Self>) {
        let key = format!("img:{}", img.key());
        self.busy.insert(key.clone());
        cx.notify();
        let script = image_delete_script(&img.id, refs.as_deref());
        let untag = refs.is_some();
        self.dk(cx, script, move |v, out, cx| {
            v.busy.remove(&key);
            v.force = true;
            v.force_lists = true;
            match out {
                Ok(o) => {
                    let (status, text) = last_result(&o.stdout);
                    match status.as_str() {
                        "ok" if untag => overlay::ok(cx, format!("Tag {} removed", img.reference())),
                        "ok" => overlay::ok(cx, format!("Image {} deleted", if img.untagged() { img.short() } else { img.reference() })),
                        "gone" => overlay::toast(cx, Tone::Warn, "The image is not on the server now."),
                        "inuse" => overlay::err(cx, format!("A container uses this image now: {text}")),
                        "fail" => overlay::err(cx, format!("Could not delete the image: {text}")),
                        _ => overlay::err(cx, format!("Could not delete the image: {}", tail_text(&o))),
                    }
                }
                Err(e) => overlay::err(cx, format!("{e:#}")),
            }
        });
    }

    fn open_pull(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let parent = cx.entity().downgrade();
        let (ctx, sudo) = (self.ctx.clone(), self.sudo);
        let d = cx.new(|cx| dialogs::PullDialog::new(ctx, parent, sudo, window, cx));
        overlay::open_modal(cx, d.into());
    }

    // ---------------------------------------------------------------- volumes

    fn volume_users(&self, name: &str) -> Vec<String> {
        self.containers.iter().filter(|c| c.mounts.iter().any(|m| m == name)).map(|c| c.name.clone()).collect()
    }

    pub(super) fn render_volumes(&mut self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let toolbar = self.list_toolbar(
            t,
            None,
            vec![
                ui::button("vol-sizes", "Read sizes").icon("hard-drive").loading(self.sizes_busy).tooltip("Runs docker system df -v. Can take a while on big volumes.").on_click(cx.listener(|v, _, _, cx| v.read_sizes(cx))).render(t).into_any_element(),
                ui::button("vol-prune", "Prune").icon("eraser").on_click(cx.listener(|v, _, window, cx| v.open_prune(PruneKind::Volumes, window, cx))).render(t).into_any_element(),
                ui::primary("vol-new", "Create volume").icon("plus").on_click(cx.listener(|v, _, window, cx| v.create_volume(window, cx))).render(t).into_any_element(),
                self.refresh_btn(t, cx),
            ],
        );
        if let Some(s) = self.list_state(t, Tab::Volumes, "volumes", cx) {
            return v_flex().gap(px(10.)).child(toolbar).child(s).into_any_element();
        }
        if self.volumes.is_empty() {
            return v_flex().gap(px(10.)).child(toolbar).child(ui::empty_state(t, "database", "This server has no volumes.", "Docker makes a volume when a container needs one.", vec![])).into_any_element();
        }
        let rows_data: Vec<Volume> = self.volumes.iter().filter(|v| self.lq.is_empty() || v.name.to_lowercase().contains(&self.lq) || v.project.to_lowercase().contains(&self.lq)).cloned().collect();
        if rows_data.is_empty() {
            return v_flex().gap(px(10.)).child(toolbar).child(self.no_match(t, "volumes", cx)).into_any_element();
        }
        let header = h_flex()
            .px(px(14.))
            .py(px(8.))
            .gap(px(10.))
            .child(div().flex_1().min_w(px(180.)).child(ui::th(t, "NAME")))
            .child(div().w(px(70.)).child(ui::th(t, "DRIVER")))
            .child(div().w(px(80.)).child(ui::th(t, "SIZE")))
            .child(div().w(px(150.)).child(ui::th(t, "IN USE")))
            .child(div().w(px(220.)).child(ui::th(t, "MOUNT POINT")))
            .child(div().w(px(64.)))
            .into_any_element();
        let mut rows = vec![header];
        for vol in rows_data {
            let users = self.volume_users(&vol.name);
            let busy = self.busy.contains(&format!("vol:{}", vol.name));
            let weak = cx.entity().downgrade();
            let mut items: MenuItems = vec![];
            let (n, m) = (vol.name.clone(), vol.mountpoint.clone());
            items.push(("copy", "Copy name".into(), false, Rc::new(move |_, cx: &mut App| copy(cx, n.clone(), "Name"))));
            if !m.is_empty() {
                items.push(("folder", "Copy mount point".into(), false, Rc::new(move |_, cx: &mut App| copy(cx, m.clone(), "Path"))));
            }
            if users.is_empty() && vol.stack.is_empty() {
                let (w, v2) = (weak.clone(), vol.clone());
                items.push(("trash-2", "Delete volume…".into(), true, Rc::new(move |window: &mut Window, cx: &mut App| {
                    let v2 = v2.clone();
                    let _ = w.update(cx, |v, cx| v.confirm_delete_volume(v2, window, cx));
                })));
            }
            let tt = t.clone();
            let size = self.vol_sizes.get(&vol.name).map(|s| ui::bytes(*s)).unwrap_or("—".into());
            rows.push(
                h_flex()
                    .px(px(14.))
                    .py(px(7.))
                    .gap(px(10.))
                    .items_center()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w(px(180.))
                            .gap(px(6.))
                            .items_center()
                            .child(div().truncate().text_size(px(12.5)).font_weight(FontWeight::MEDIUM).when(vol.anonymous, |d| d.font_family(MONO)).child(if vol.anonymous { vol.name.chars().take(16).collect::<String>() + "…" } else { vol.name.clone() }))
                            .when(vol.anonymous, |d| d.child(ui::pill(t, "anonymous", Tone::Muted)))
                            .when(!vol.project.is_empty(), |d| d.child(ui::pill(t, format!("stack {}", vol.project), Tone::Accent)))
                            .when(!vol.stack.is_empty(), |d| d.child(ui::pill(t, "swarm", Tone::Muted))),
                    )
                    .child(div().w(px(70.)).text_size(px(12.)).text_color(t.muted).child(vol.driver.clone()))
                    .child(div().w(px(80.)).text_size(px(12.)).font_family(MONO).child(size))
                    .child(div().w(px(150.)).flex().child(if users.is_empty() { ui::pill(t, "unused", Tone::Muted) } else { ui::pill(t, users.join(", "), Tone::Success).max_w(px(148.)).truncate() }))
                    .child(div().w(px(220.)).truncate().text_size(px(11.)).font_family(MONO).text_color(t.dim).child(vol.mountpoint.clone()))
                    .child(h_flex().w(px(64.)).justify_end().child(if busy {
                        ui::spinner(SharedString::from(format!("vb-{}", vol.name)), 12., t.dim).into_any_element()
                    } else {
                        ui::menu(t, format!("vmenu-{}", vol.name), move |open| ui::icon_trigger(&tt, "ellipsis", open).into_any_element(), items).into_any_element()
                    }))
                    .into_any_element(),
            );
        }
        v_flex().gap(px(10.)).child(toolbar).child(ui::card(t, rows)).child(ui::caption(t, "Storage that stays after you remove a container. A volume in use cannot be deleted.")).into_any_element()
    }

    fn read_sizes(&mut self, cx: &mut Context<Self>) {
        if self.sizes_busy {
            return;
        }
        self.sizes_busy = true;
        cx.notify();
        let script = format!("{PATHFIX}\nTL=\"\"; command -v timeout >/dev/null 2>&1 && TL=\"timeout 60\"\n$TL docker system df -v --format '{{{{json .}}}}' 2>&1");
        self.dk(cx, script, |v, out, cx| {
            v.sizes_busy = false;
            match out {
                Ok(o) if o.ok() => v.vol_sizes = parse_volsizes(&o.stdout),
                Ok(o) => overlay::err(cx, format!("Could not read the volume sizes: {}", tail_text(&o))),
                Err(e) => overlay::err(cx, format!("{e:#}")),
            }
        });
    }

    fn create_volume(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        overlay::prompt(window, cx, "Create volume", "A named volume on the local driver. Letters, digits, dot, dash and underscore.", "Name", "", false, "Create", move |name, _, cx| {
            let name = name.trim().to_owned();
            if !valid_volume_name(&name) {
                overlay::err(cx, "Use letters, digits, '.', '-' or '_', starting with a letter or digit.");
                return;
            }
            let _ = weak.update(cx, |v, cx| {
                v.dk(cx, volume_create_script(&name), move |v, out, cx| {
                    v.force = true;
                    v.force_lists = true;
                    match out.map(|o| last_result(&o.stdout)) {
                        Ok((s, _)) if s == "ok" => overlay::ok(cx, format!("Volume {name} created")),
                        Ok((s, _)) if s == "exists" => overlay::toast(cx, Tone::Warn, format!("A volume named {name} exists already.")),
                        Ok((_, text)) => overlay::err(cx, format!("Could not create the volume: {text}")),
                        Err(e) => overlay::err(cx, format!("{e:#}")),
                    }
                });
            });
        });
    }

    fn confirm_delete_volume(&mut self, vol: Volume, window: &mut Window, cx: &mut Context<Self>) {
        if !valid_volume_name(&vol.name) {
            overlay::err(cx, "Rigs cannot delete a volume with this name.");
            return;
        }
        let mut lines = vec!["You lose the data in the volume. You cannot undo this.".to_owned()];
        if !vol.project.is_empty() {
            lines.push(format!("Stack {} makes a new empty volume on its next deploy.", vol.project));
        }
        let weak = cx.entity().downgrade();
        let spec = AskSpec { title: format!("Delete volume {}?", vol.name), lines, detail: (!vol.mountpoint.is_empty()).then(|| vol.mountpoint.clone()), check: None, typed: Some(vol.name.clone()), confirm: "Delete".into(), danger: true };
        ask(window, cx, spec, move |_, _, cx| {
            let name = vol.name.clone();
            let _ = weak.update(cx, |v, cx| {
                let key = format!("vol:{name}");
                v.busy.insert(key.clone());
                cx.notify();
                v.dk(cx, volume_delete_script(&name), move |v, out, cx| {
                    v.busy.remove(&key);
                    v.force = true;
                    v.force_lists = true;
                    match out {
                        Ok(o) => {
                            let (s, text) = last_result(&o.stdout);
                            match s.as_str() {
                                "ok" => overlay::ok(cx, format!("Volume {name} deleted")),
                                "gone" => overlay::toast(cx, Tone::Warn, "This volume is not on the server now."),
                                "inuse" => overlay::err(cx, format!("A container uses this volume now: {text}")),
                                _ => overlay::err(cx, format!("Could not delete the volume: {}", if text.is_empty() { tail_text(&o) } else { text })),
                            }
                        }
                        Err(e) => overlay::err(cx, format!("{e:#}")),
                    }
                });
            });
        });
    }

    // ---------------------------------------------------------------- networks

    fn network_users(&self, n: &Network) -> usize {
        self.containers.iter().filter(|c| c.networks.iter().any(|x| x == &n.name)).count()
    }

    pub(super) fn render_networks(&mut self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let toolbar = self.list_toolbar(
            t,
            None,
            vec![
                ui::button("net-prune", "Remove unused").icon("eraser").on_click(cx.listener(|v, _, window, cx| v.open_prune(PruneKind::Networks, window, cx))).render(t).into_any_element(),
                ui::primary("net-new", "Create network").icon("plus").on_click(cx.listener(|v, _, window, cx| v.open_create_network(window, cx))).render(t).into_any_element(),
                self.refresh_btn(t, cx),
            ],
        );
        if let Some(s) = self.list_state(t, Tab::Networks, "networks", cx) {
            return v_flex().gap(px(10.)).child(toolbar).child(s).into_any_element();
        }
        if self.networks.is_empty() {
            return v_flex().gap(px(10.)).child(toolbar).child(ui::empty_state(t, "network", "Docker shows no networks.", "Docker always has the bridge, host and none networks. Select Refresh to read them again.", vec![])).into_any_element();
        }
        let rows_data: Vec<Network> = self.networks.iter().filter(|n| self.lq.is_empty() || n.name.to_lowercase().contains(&self.lq) || n.driver.contains(&self.lq)).cloned().collect();
        if rows_data.is_empty() {
            return v_flex().gap(px(10.)).child(toolbar).child(self.no_match(t, "networks", cx)).into_any_element();
        }
        let header = h_flex()
            .px(px(14.))
            .py(px(8.))
            .gap(px(10.))
            .child(div().flex_1().min_w(px(180.)).child(ui::th(t, "NAME")))
            .child(div().w(px(80.)).child(ui::th(t, "DRIVER")))
            .child(div().w(px(70.)).child(ui::th(t, "SCOPE")))
            .child(div().w(px(140.)).child(ui::th(t, "SUBNET")))
            .child(div().w(px(90.)).child(ui::th(t, "CONTAINERS")))
            .child(div().w(px(64.)))
            .into_any_element();
        let mut rows = vec![header];
        for n in rows_data {
            let users = self.network_users(&n);
            let busy = self.busy.contains(&format!("net:{}", n.id));
            let short: String = n.id.chars().take(12).collect();
            let action: AnyElement = if busy {
                ui::spinner(SharedString::from(format!("nb-{short}")), 12., t.dim).into_any_element()
            } else if n.system() {
                ui::icon_button(t, SharedString::from(format!("nl-{short}")), "lock", if n.name == "ingress" || n.name == "docker_gwbridge" { "Swarm uses this network." } else { "Docker needs this network." }, |_, _, _| {}).opacity(0.5).into_any_element()
            } else {
                let n2 = n.clone();
                ui::icon_button(t, SharedString::from(format!("nd-{short}")), "trash-2", if users > 0 { "Containers use this network" } else { "Delete network" }, |_, _, _| {}).on_click(cx.listener(move |v, _, _, cx| v.confirm_delete_network(n2.clone(), cx))).into_any_element()
            };
            rows.push(
                h_flex()
                    .px(px(14.))
                    .py(px(7.))
                    .gap(px(10.))
                    .items_center()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w(px(180.))
                            .gap(px(6.))
                            .items_center()
                            .child(div().truncate().text_size(px(12.5)).font_weight(FontWeight::MEDIUM).child(n.name.clone()))
                            .when(n.system(), |d| d.child(ui::pill(t, "system", Tone::Muted)))
                            .when(n.internal, |d| d.child(ui::pill(t, "internal", Tone::Warn)))
                            .when(n.ipv6, |d| d.child(ui::pill(t, "+IPv6", Tone::Muted)))
                            .when(!n.project.is_empty(), |d| d.child(ui::pill(t, format!("stack {}", n.project), Tone::Accent))),
                    )
                    .child(div().w(px(80.)).text_size(px(12.)).text_color(t.muted).child(n.driver.clone()))
                    .child(div().w(px(70.)).text_size(px(12.)).text_color(t.muted).child(n.scope.clone()))
                    .child(div().w(px(140.)).text_size(px(12.)).font_family(MONO).text_color(if n.subnet.is_empty() { t.dim } else { t.foreground }).child(if n.subnet.is_empty() { "—".into() } else { n.subnet.clone() }))
                    .child(div().w(px(90.)).text_size(px(12.)).font_family(MONO).child(users.to_string()))
                    .child(h_flex().w(px(64.)).justify_end().child(action))
                    .into_any_element(),
            );
        }
        v_flex().gap(px(10.)).child(toolbar).child(ui::card(t, rows)).child(ui::caption(t, "Containers on one user-made network reach each other by name.")).into_any_element()
    }

    fn confirm_delete_network(&mut self, n: Network, cx: &mut Context<Self>) {
        let users = self.network_users(&n);
        let mut body = "Docker removes the network. Containers must be disconnected first.".to_owned();
        if !n.project.is_empty() {
            body.push_str(&format!(" Compose makes this network again on the next deploy of {}.", n.project));
        }
        if users > 0 {
            body.push_str(&format!(" {} on it now, so Docker refuses until they are removed or disconnected.", plural(users, "container is", "containers are")));
        }
        let weak = cx.entity().downgrade();
        overlay::confirm(cx, format!("Delete network {}?", n.name), body, Some(n.id.clone()), "Delete", true, move |_, cx| {
            let n = n.clone();
            let _ = weak.update(cx, |v, cx| {
                let key = format!("net:{}", n.id);
                v.busy.insert(key.clone());
                cx.notify();
                v.dk(cx, network_delete_script(&n.id), move |v, out, cx| {
                    v.busy.remove(&key);
                    v.force = true;
                    v.force_lists = true;
                    match out {
                        Ok(o) => {
                            let (s, text) = last_result(&o.stdout);
                            match s.as_str() {
                                "ok" => overlay::ok(cx, format!("Network {} deleted", n.name)),
                                "gone" => overlay::toast(cx, Tone::Warn, "This network is not on the server now."),
                                "inuse" => overlay::err(cx, format!("Containers use this network now: {text}")),
                                _ => overlay::err(cx, format!("Could not delete the network: {}", if text.is_empty() { tail_text(&o) } else { text })),
                            }
                        }
                        Err(e) => overlay::err(cx, format!("{e:#}")),
                    }
                });
            });
        });
    }

    fn open_create_network(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let parent = cx.entity().downgrade();
        let (ctx, sudo) = (self.ctx.clone(), self.sudo);
        let d = cx.new(|cx| dialogs::NetworkDialog::new(ctx, parent, sudo, window, cx));
        overlay::open_modal(cx, d.into());
    }
}
