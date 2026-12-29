//! Friends home. The illustration is bundled. Live thumbnails never leave the local IPC pipe.
use super::*;
use egui::{pos2, vec2, Align, Layout, Pos2, Rect, StrokeKind};

type FriendId = [u8; 16];

pub(super) fn logo(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(51., 42.), Sense::hover());
    let p = ui.painter();
    let ink = if pal().light {
        c_accent()
    } else {
        pal().accent_text.lerp_to_gamma(c_accent(), 0.6)
    };
    let back = Rect::from_min_size(rect.min + vec2(1., 4.), vec2(38., 24.));
    let front = back.translate(vec2(10., 9.));
    let stroke = Stroke::new(3.4, ink);
    p.rect_stroke(back, 4, stroke, StrokeKind::Middle);
    p.rect_filled(front, 4, c_side());
    p.rect_stroke(front, 4, stroke, StrokeKind::Middle);
    draw_ico(p, Ico::Play, front.center(), 13., ink);
}

fn row(ui: &mut egui::Ui, height: f32) -> Rect {
    ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover())
        .0
}
fn at(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect::from_min_size(pos2(x, y), vec2(w, h))
}
fn child(ui: &mut egui::Ui, r: Rect, id: impl std::hash::Hash + std::fmt::Debug) -> egui::Ui {
    ui.new_child(
        egui::UiBuilder::new()
            .id_salt(id)
            .max_rect(r)
            .layout(Layout::top_down(Align::Min)),
    )
}
fn label(ui: &egui::Ui, pos: Pos2, text: &str, font: FontId, color: Color32) -> Rect {
    ui.painter()
        .text(pos, Align2::LEFT_CENTER, text, font, color)
}
fn clipped(ui: &egui::Ui, pos: Pos2, w: f32, text: &str, font: FontId, col: Color32) {
    let mut job = egui::text::LayoutJob::simple_singleline(text.into(), font, col);
    job.wrap.max_width = w.max(1.);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = ui.painter().layout_job(job);
    ui.painter()
        .galley(pos - vec2(0., galley.size().y / 2.), galley, col);
}

#[derive(PartialEq, Clone, Copy)]
enum Kind {
    Primary,
    Normal,
    Overlay,
    Quiet,
    Disabled,
}
fn action(
    ui: &mut egui::Ui,
    key: impl std::hash::Hash + std::fmt::Debug,
    r: Rect,
    icon: Option<Ico>,
    text: &str,
    kind: Kind,
) -> egui::Response {
    let enabled = kind != Kind::Disabled;
    let resp = ui.interact(
        r,
        ui.scope_id().with(key),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let resp = if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    };
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, text));
    let pl = pal();
    let (bg, hover, down, col) = match kind {
        Kind::Primary => (pl.accent, pl.accent_hover, pl.accent_press, Color32::WHITE),
        Kind::Overlay => (
            Color32::from_rgba_unmultiplied(29, 36, 50, 229),
            rgb(0x43506a),
            rgb(0x202738),
            Color32::WHITE,
        ),
        Kind::Quiet => (Color32::TRANSPARENT, pl.btn, pl.btn_press, pl.text),
        _ => (pl.btn, pl.btn_hover, pl.btn_press, pl.text),
    };
    let p = ui.painter();
    let fill = if resp.is_pointer_button_down_on() {
        down
    } else if enabled && resp.hovered() {
        hover
    } else {
        bg
    };
    let opacity = if enabled { 1. } else { 0.45 };
    p.rect_filled(r, 8, fill.gamma_multiply(opacity));
    if resp.has_focus() {
        p.rect_stroke(
            r.expand(2.),
            9,
            Stroke::new(1.5, pl.accent_text),
            StrokeKind::Inside,
        );
    }
    let col = col.gamma_multiply(opacity);
    let font = if r.height() >= 38. {
        bold(15.)
    } else {
        bold(13.)
    };
    let galley = p.layout_no_wrap(text.into(), font, col);
    let offset = if icon.is_some() && !text.is_empty() {
        26.
    } else {
        0.
    };
    let start = r.center().x - (galley.size().x + offset) / 2.;
    if let Some(ico) = icon {
        draw_ico(
            p,
            ico,
            pos2(
                if text.is_empty() {
                    r.center().x
                } else {
                    start + 9.
                },
                r.center().y,
            ),
            if ico == Ico::Play { 14. } else { 18. },
            col,
        );
    }
    p.galley(
        pos2(start + offset, r.center().y - galley.size().y / 2.),
        galley,
        col,
    );
    resp
}

fn cover_uv(size: Vec2, rect: Rect) -> Rect {
    let ratio = rect.aspect_ratio() / (size.x / size.y);
    Rect::from_center_size(pos2(0.5, 0.5), vec2(ratio.min(1.), (1. / ratio).min(1.)))
}

impl GuiApp {
    fn home_avatar(&mut self, ui: &mut egui::Ui, id: FriendId, r: Rect, hero: bool) {
        let profile = self.book.profiles.get(&id).cloned().unwrap_or_default();
        let p = ui.painter();
        if hero {
            p.circle_filled(r.center(), r.width() / 2. + 2., Color32::WHITE);
        }
        p.circle_filled(r.center(), r.width() / 2., pal().btn);
        let mut area = child(ui, r, ("friend-photo", id, hero));
        if crate::profileui::avatar(&mut area, &profile, id, r.width()).clicked() {
            if id == self.book.me.id {
                self.open_profile();
            } else {
                self.viewed_profile = Some(id);
            }
        }
    }

    fn home_banner(&mut self, ui: &mut egui::Ui, busy: bool) {
        let h = (ui.available_width() * 0.305)
            .clamp(215., (ui.ctx().content_rect().height() * 0.38).max(215.));
        let rect = row(ui, h);
        if !ui.is_rect_visible(rect) {
            return;
        }
        let pending = if busy {
            None
        } else {
            self.friend_pending_invites.first().cloned()
        };
        let viewing = self.join.as_ref().is_some_and(Session::active);
        let hosting = self.host.as_ref().is_some_and(Session::active);
        let session = if viewing {
            self.join.as_mut()
        } else if hosting {
            self.host.as_mut()
        } else {
            None
        };
        let mut tex = None;
        let mut elapsed = None;
        let mut info = String::new();
        let mut muted = None;
        if let Some(s) = session {
            if s.connected {
                drive_preview(ui.ctx(), self.show_preview, s);
                if self.show_preview {
                    tex = s.preview_tex.clone();
                }
                elapsed = s.connected_at.map(|t| t.elapsed().as_secs());
                info = s.video_info.clone();
                muted = s.viewer_muted;
            }
        }
        let live = tex.is_some();
        let tex = tex.unwrap_or_else(|| {
            self.coast
                .get_or_insert_with(|| {
                    let img = image::load_from_memory(include_bytes!("../../assets/coast.png"))
                        .expect("bundled coast.png")
                        .into_rgba8();
                    let pixels = egui::ColorImage::from_rgba_unmultiplied(
                        [img.width() as usize, img.height() as usize],
                        img.as_raw(),
                    );
                    ui.ctx()
                        .load_texture("coast", pixels, egui::TextureOptions::LINEAR)
                })
                .clone()
        });
        egui::Image::new((tex.id(), rect.size()))
            .uv(cover_uv(tex.size_vec2(), rect))
            .corner_radius(12)
            .paint_at(ui, rect);
        let x = rect.left() + 19.;
        let y = rect.bottom() - 56.;
        let white = Color32::WHITE;
        let id = if viewing {
            self.join_from
        } else if hosting {
            Some(self.book.me.id)
        } else {
            pending.as_ref().map(|(_, id)| *id)
        };
        let back = id.is_some_and(|id| self.rejoin_from.is_some_and(|(r, _)| r == id));
        let name = id.and_then(|id| {
            self.book
                .friends
                .iter()
                .find(|f| f.id == id)
                .map(|f| f.name.as_str())
        });
        let (title, sub) = if viewing {
            (
                name.unwrap_or("Просмотр"),
                if elapsed.is_some() {
                    "Показывает экран"
                } else {
                    "Подключение…"
                },
            )
        } else if hosting {
            (
                self.book.me.name.as_str(),
                if elapsed.is_some() {
                    "Вы показываете экран"
                } else {
                    "Ждём зрителя"
                },
            )
        } else if pending.is_some() {
            (
                name.unwrap_or("Друг"),
                if back {
                    "Можно вернуться к просмотру"
                } else {
                    "Приглашает посмотреть экран"
                },
            )
        } else if busy {
            ("Проверка трансляции", "Тест на этом компьютере")
        } else {
            (
                "Покажите свой экран",
                "Пригласите друга или подключитесь по коду",
            )
        };
        if live {
            ui.painter()
                .rect_filled(rect, 12, Color32::from_black_alpha(45));
            ui.painter().rect_filled(
                at(x - 10., y - 75., (rect.width() * 0.50).max(355.), 126.),
                10,
                Color32::from_rgba_unmultiplied(10, 16, 28, 196),
            );
        }
        if elapsed.is_some() || pending.is_some() {
            let top = rect.top() + 15.;
            let chip = at(x, top, 96., 26.);
            ui.painter().rect_filled(chip, 6, rgb(0xdf3944));
            ui.painter()
                .circle_filled(pos2(x + 13., top + 13.), 4., white);
            label(ui, pos2(x + 23., top + 13.), "В ЭФИРЕ", bold(12.), white);
            if let Some(t) = elapsed {
                ui.painter().rect_filled(
                    at(x + 102., top, 88., 26.),
                    6,
                    Color32::from_black_alpha(130),
                );
                label(
                    ui,
                    pos2(x + 111., top + 13.),
                    &format!("{:02}:{:02}:{:02}", t / 3600, (t / 60) % 60, t % 60),
                    bold(14.),
                    white,
                );
                ui.ctx().request_repaint_after(Duration::from_secs(1));
            }
        }
        let tx = x + if id.is_some() { 65. } else { 0. };
        label(
            ui,
            pos2(tx + 1., y - 24.),
            sub,
            FontId::proportional(14.),
            Color32::from_black_alpha(185),
        );
        clipped(
            ui,
            pos2(tx, y - 49.),
            rect.width() * 0.47 - (tx - x),
            title,
            bold(23.),
            white,
        );
        label(
            ui,
            pos2(tx, y - 25.),
            sub,
            FontId::proportional(14.),
            rgb(0xe0e5f3),
        );
        if let Some(id) = id {
            self.home_avatar(ui, id, at(x + 2., y - 63., 49., 49.), true);
        }
        if let Some((inv, id)) = pending {
            if action(
                ui,
                "accept",
                at(x, y, 151., 39.),
                Some(Ico::Play),
                if back {
                    "Вернуться"
                } else {
                    "Смотреть"
                },
                Kind::Primary,
            )
            .clicked()
            {
                self.accept_invite(ui.ctx(), inv.clone(), id);
            }
            if action(
                ui,
                "decline",
                at(x + 163., y, 122., 39.),
                Some(Ico::Cross),
                "Отклонить",
                Kind::Overlay,
            )
            .clicked()
            {
                self.decline_invite(&inv, id);
            }
        } else if viewing {
            let connected = elapsed.is_some();
            if action(
                ui,
                "raise",
                at(x, y, 175., 39.),
                Some(Ico::Play),
                if connected {
                    "Открыть окно"
                } else {
                    "Подключение"
                },
                Kind::Primary,
            )
            .clicked()
            {
                if connected {
                    if let Some(s) = self.join.as_mut() {
                        s.proc.send("RAISE");
                    }
                } else {
                    self.page = Page::Join;
                }
            }
            if !info.is_empty() {
                ui.painter()
                    .rect_filled(at(x + 187., y + 2., 151., 35.), 7, rgb(0x242d40));
                label(ui, pos2(x + 200., y + 19.), &info, bold(13.), white);
            }
            if let Some(m) = muted {
                if action(
                    ui,
                    "mute",
                    at(rect.right() - 56., y, 39., 39.),
                    Some(Ico::Speaker(m)),
                    "",
                    Kind::Overlay,
                )
                .on_hover_text(if m {
                    "Включить звук"
                } else {
                    "Выключить звук"
                })
                .clicked()
                {
                    if let Some(s) = self.join.as_mut() {
                        s.proc.send("MUTE");
                    }
                }
            }
        } else if busy {
            if hosting && !info.is_empty() {
                ui.painter()
                    .rect_filled(at(x + 207., y + 2., 151., 35.), 7, rgb(0x242d40));
                label(ui, pos2(x + 218., y + 19.), &info, bold(13.), white);
            }
            if action(
                ui,
                "session",
                at(x, y, 196., 39.),
                Some(Ico::Monitor),
                "К трансляции",
                Kind::Primary,
            )
            .clicked()
            {
                self.page = if hosting { Page::Host } else { Page::Test };
            }
        } else {
            if action(
                ui,
                "host",
                at(x, y, 193., 39.),
                Some(Ico::Monitor),
                "Транслировать",
                Kind::Primary,
            )
            .clicked()
            {
                self.open_host_picker();
            }
            if action(
                ui,
                "join",
                at(x + 205., y, 137., 39.),
                Some(Ico::Play),
                "Смотреть",
                Kind::Overlay,
            )
            .clicked()
            {
                self.join_media_key = None;
                if self.join.is_some() {
                    self.note_left_show();
                    self.join = None;
                    self.input.clear();
                    self.start_error = None;
                }
                self.page = Page::Join;
            }
        }
    }

    pub(super) fn open_host_picker(&mut self) {
        if !self.host.as_ref().is_some_and(Session::active) {
            self.host = None;
            self.broadcast_target = None;
            self.manual_broadcast = false;
        }
        self.windows = wincap::list_windows();
        self.thumbs.last_list = Instant::now();
        self.page = Page::Host;
    }
    pub(super) fn friends_page(&mut self, ui: &mut egui::Ui) {
        let busy = self.host.as_ref().is_some_and(Session::active)
            || self.join.as_ref().is_some_and(Session::active)
            || self.test.is_some();
        let head = row(ui, 42.);
        label(ui, head.left_center(), "Друзья", bold(32.), c_text());
        let x = head.right();
        if action(
            ui,
            "code",
            at(x - 326., head.top(), 124., 40.),
            Some(Ico::Copy),
            "Мой код",
            Kind::Normal,
        )
        .clicked()
        {
            self.friend_show_my_code = true;
            self.friend_add_open = false;
            self.friend_rename_id = None;
        }
        if action(
            ui,
            "add",
            at(x - 188., head.top(), 188., 40.),
            Some(Ico::Add),
            "Добавить друга",
            Kind::Primary,
        )
        .clicked()
        {
            self.friend_add_open = true;
            self.friend_show_my_code = false;
            self.friend_rename_id = None;
            self.friend_error = None;
        }
        ui.add_space(6.);
        self.home_banner(ui, busy);
        ui.add_space(10.);
        if !self.friend_add_open {
            if let Some(e) = &self.friend_error {
                error_text(ui, e);
            } else if let Some(ok) = &self.friend_ok {
                ui.label(RichText::new(ok).color(c_green()).size(13.));
            }
        }
        let header = row(ui, 38.);
        let x = header.right();
        let cy = header.center().y;
        let search = at(x - 265., cy - 17., 265., 34.);
        let resp = ui.place(
            search,
            egui::TextEdit::singleline(&mut self.friend_search)
                .hint_text("Поиск")
                .desired_width(265.)
                .frame(egui::Frame::new().inner_margin(Margin {
                    left: 38,
                    right: 10,
                    top: 8,
                    bottom: 8,
                })),
        );
        let p = ui.painter();
        p.rect_stroke(
            search,
            8,
            Stroke::new(
                1.,
                if resp.has_focus() {
                    pal().accent_text
                } else {
                    pal().btn_press
                },
            ),
            StrokeKind::Inside,
        );
        draw_ico(
            p,
            Ico::Search,
            pos2(search.left() + 19., cy),
            17.,
            c_muted(),
        );
        let title = label(ui, header.left_center(), "Все друзья", bold(20.), c_text());
        let filter = at(title.right() + 54., cy - 15., 94., 30.);
        if !self.online_only {
            ui.painter()
                .rect_stroke(filter, 8, Stroke::new(1., c_border()), StrokeKind::Inside);
        }
        if action(
            ui,
            "online",
            filter,
            self.online_only.then_some(Ico::Check),
            "В сети",
            if self.online_only {
                Kind::Primary
            } else {
                Kind::Quiet
            },
        )
        .on_hover_text("Показывать только друзей в сети")
        .clicked()
        {
            self.online_only = !self.online_only;
        }
        let now = unix_now();
        let n = self.book.friends.len();
        let query = self.friend_search.trim().to_lowercase();
        let watching = self
            .join
            .as_ref()
            .is_some_and(|s| s.active() && s.connected);
        let mut rows: Vec<_> = self
            .book
            .friends
            .iter()
            .filter_map(|f| {
                let live = (watching && self.join_from == Some(f.id))
                    || self
                        .friend_pending_invites
                        .iter()
                        .any(|(_, id)| *id == f.id);
                let online =
                    live || friends::is_online(self.friend_last_seen.get(&f.id).copied(), now, n);
                if (self.online_only && !online) || !f.name.to_lowercase().contains(&query) {
                    return None;
                }
                Some((f.id, f.name.clone(), online, live))
            })
            .collect();
        rows.sort_by_key(|(_, name, online, live)| (!*live, !*online, name.to_lowercase()));
        label(
            ui,
            pos2(title.right() + 10., cy),
            &rows.len().to_string(),
            bold(20.),
            pal().faint,
        );
        if rows.is_empty() {
            ui.add_space(16.);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new(if n == 0 {
                        "Здесь появятся ваши друзья"
                    } else {
                        "Никого не найдено"
                    })
                    .font(bold(18.)),
                );
                if n == 0 {
                    ui.label(
                        RichText::new("Отправьте другу свой код или добавьте его по коду.")
                            .color(c_muted()),
                    );
                } else if ui.button("Сбросить фильтры").clicked() {
                    self.friend_search.clear();
                    self.online_only = false;
                }
            });
        }
        self.watch_sent
            .retain(|_, (_, t)| t.elapsed() < Duration::from_secs(friends::INVITE_TTL_SECS));
        let mut remove = None;
        let mut invite = None;
        let mut request = None;
        let mut cancel = None;
        let retry = crate::ntfy::retry_after_seconds();
        for (i, (id, name, online, live)) in rows.into_iter().enumerate() {
            let r = row(ui, 54.);
            if !ui.is_rect_visible(r.expand(6.)) {
                continue;
            }
            let cy = r.center().y;
            let x = r.left() + 66.;
            let end = r.right() - 48.;
            if i > 0 {
                ui.painter()
                    .hline(x..=r.right(), r.top() - 5., Stroke::new(1., c_border()));
            }
            self.home_avatar(ui, id, at(r.left() + 4., cy - 23., 46., 46.), false);
            let profile = self.book.profiles.get(&id);
            let status = profile.map(|p| p.status.as_str()).unwrap_or("");
            let (state, color) = if live {
                (
                    "В эфире",
                    rgb(if pal().light { 0xcd2c3c } else { 0xff636c }),
                )
            } else if online {
                ("В сети", c_green())
            } else {
                ("Не в сети", pal().faint)
            };
            let desc = if status.is_empty() {
                state.to_owned()
            } else {
                format!("{state}  ·  {status}")
            };
            let width = end
                - x
                - if online && !busy && !live {
                    365.
                } else if live {
                    170.
                } else {
                    12.
                };
            clipped(ui, pos2(x, cy - 10.), width, &name, bold(17.), c_text());
            ui.painter()
                .circle_filled(pos2(x + 5., cy + 12.), 4.5, color);
            clipped(
                ui,
                pos2(x + 17., cy + 12.),
                width - 17.,
                &desc,
                FontId::proportional(13.),
                if live { color } else { c_muted() },
            );
            if ui
                .interact(
                    at(x, cy - 22., width.max(1.), 44.),
                    ui.scope_id().with(("profile", id)),
                    Sense::click(),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(format!("{name}\n{desc}"))
                .clicked()
            {
                self.viewed_profile = Some(id);
            }
            let sent = self.watch_sent.contains_key(&id)
                || self.watch_post.as_ref().is_some_and(|(key, _)| *key == id);
            let can_request = retry == 0 && self.friend_post.is_none() && self.watch_post.is_none();
            let can_cancel = self.watch_cancel_wait.is_none() && self.watch_cancel_post.is_none();
            if live && !busy {
                let back = self.rejoin_from.is_some_and(|(r, _)| r == id);
                if action(
                    ui,
                    ("watch", id),
                    at(end - 130., cy - 16., 130., 32.),
                    Some(Ico::Play),
                    if back {
                        "Вернуться"
                    } else {
                        "Смотреть"
                    },
                    Kind::Primary,
                )
                .clicked()
                {
                    if let Some((inv, _)) = self
                        .friend_pending_invites
                        .iter()
                        .find(|(_, k)| *k == id)
                        .cloned()
                    {
                        self.accept_invite(ui.ctx(), inv, id);
                    }
                }
            } else if !busy && online {
                if action(
                    ui,
                    ("invite", id),
                    at(end - 341., cy - 16., 143., 32.),
                    Some(Ico::Add),
                    "Пригласить",
                    Kind::Normal,
                )
                .clicked()
                {
                    invite = Some(id);
                }
                let enabled = if sent { can_cancel } else { can_request };
                if action(
                    ui,
                    ("request", id),
                    at(end - 184., cy - 16., 184., 32.),
                    Some(if sent { Ico::Cross } else { Ico::Monitor }),
                    if sent {
                        "Отменить запрос"
                    } else {
                        "Попросить показ"
                    },
                    if enabled {
                        Kind::Normal
                    } else {
                        Kind::Disabled
                    },
                )
                .on_hover_text(if retry > 0 {
                    format!("Пауза сервера · {retry} с")
                } else if sent {
                    "Запрос отправлен".into()
                } else {
                    "Друг сам выберет, что показать".into()
                })
                .clicked()
                {
                    if sent {
                        cancel = Some(id);
                    } else {
                        request = Some(id);
                    }
                }
            }
            let more = action(
                ui,
                ("menu", id),
                at(r.right() - 36., cy - 17., 36., 34.),
                None,
                "•••",
                Kind::Quiet,
            );
            egui::Popup::menu(&more).show(|ui| {
                if ui.button("Профиль").clicked() {
                    self.viewed_profile = Some(id);
                    ui.close();
                }
                if (!online || live || busy) && ui.button("Пригласить").clicked() {
                    invite = Some(id);
                    ui.close();
                }
                if !online
                    && !busy
                    && !sent
                    && ui
                        .add_enabled(can_request, egui::Button::new("Попросить показ"))
                        .clicked()
                {
                    request = Some(id);
                    ui.close();
                }
                if sent
                    && ui
                        .add_enabled(can_cancel, egui::Button::new("Отменить запрос"))
                        .clicked()
                {
                    cancel = Some(id);
                    ui.close();
                }
                if let Some((inv, _)) = self
                    .friend_pending_invites
                    .iter()
                    .find(|(_, key)| *key == id)
                    .cloned()
                {
                    if ui.button("Отклонить приглашение").clicked() {
                        self.decline_invite(&inv, id);
                        ui.close();
                    }
                }
                if ui.button("Переименовать у себя").clicked() {
                    self.friend_rename_id = Some(id);
                    self.friend_rename_input = name.clone();
                    self.friend_add_open = false;
                    self.friend_show_my_code = false;
                    ui.close();
                }
                if ui.button("Убрать из друзей").clicked() {
                    remove = Some(id);
                    ui.close();
                }
            });
        }
        if let Some(id) = remove {
            self.remove_friend(id);
        }
        if let Some(id) = invite {
            self.invite_friend(ui.ctx(), id);
        }
        self.watch_actions(request, cancel);
        self.friend_dialogs(ui);
    }
}

#[test]
fn cover_is_center_cropped_without_stretching() {
    for size in [vec2(1920., 1080.), vec2(1080., 1920.), vec2(800., 160.)] {
        let dest = at(0., 0., 900., 300.);
        let uv = cover_uv(size, dest);
        assert_eq!(uv.center(), pos2(0.5, 0.5));
        assert!(uv.width() <= 1. && uv.height() <= 1.);
        assert!((uv.aspect_ratio() * size.x / size.y - dest.aspect_ratio()).abs() < 0.001);
    }
}
