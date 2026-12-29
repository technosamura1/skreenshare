//! Shared controls for the broadcast, viewing and settings pages.
use super::*;
use egui::{pos2, vec2, Rect, StrokeKind};

pub(super) fn tabs(
    ui: &mut egui::Ui,
    id: &str,
    items: &[(Ico, &str)],
    current: u32,
) -> Option<u32> {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 44.), Sense::hover());
    let w = r.width() / items.len() as f32;
    let mut next = None;
    let p = ui.painter();
    p.hline(r.x_range(), r.bottom() - 1., Stroke::new(1., c_border()));
    for (i, (icon, name)) in items.iter().enumerate() {
        let rect = Rect::from_min_size(r.min + vec2(w * i as f32, 0.), vec2(w, 42.));
        let resp = ui
            .interact(rect, ui.scope_id().with((id, i)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, *name));
        let selected = current == i as u32;
        let t = hover_t(ui.ctx(), &resp);
        let on = ui
            .ctx()
            .animate_bool_with_time(resp.id.with("tab"), selected, anim_secs(0.14));
        p.rect_filled(
            rect.shrink2(vec2(3., 3.)),
            8,
            pal().btn.gamma_multiply(t * 0.45),
        );
        if on > 0. {
            let len = (rect.width() - 20.) * on;
            p.rect_filled(
                Rect::from_center_size(pos2(rect.center().x, r.bottom() - 1.), vec2(len, 3.)),
                2,
                c_accent(),
            );
        }
        let col = c_muted()
            .lerp_to_gamma(c_text(), t)
            .lerp_to_gamma(pal().accent_text, on);
        let text = p.layout_no_wrap((*name).into(), bold(15.), col);
        let x = rect.center().x - (text.size().x + 29.) / 2.;
        draw_ico(p, *icon, pos2(x + 10., rect.center().y), 19., col);
        p.galley(
            pos2(x + 29., rect.center().y - text.size().y / 2.),
            text,
            col,
        );
        if resp.clicked() {
            next = Some(i as u32);
        }
    }
    next
}

pub(super) fn modes(ui: &mut egui::Ui, game: &mut bool) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("Режим просмотра").font(bold(17.)));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new("Во время просмотра  ·  F3")
                    .size(13.)
                    .color(c_muted()),
            );
        });
    });
    let gap = 14.;
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 86.), Sense::hover());
    let w = (r.width() - gap) / 2.;
    for (i, (ico, name, note)) in [
        (Ico::Watch, "Кино", "Синхронизация речи и картинки"),
        (Ico::Pad, "Игра", "Минимальная задержка"),
    ]
    .into_iter()
    .enumerate()
    {
        let tile = Rect::from_min_size(r.min + vec2(i as f32 * (w + gap), 0.), vec2(w, r.height()));
        let resp = ui
            .interact(tile, ui.scope_id().with(("mode", i)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, name));
        let selected = *game == (i == 1);
        let t =
            ui.ctx()
                .animate_bool_with_time(resp.id.with("selected"), selected, anim_secs(0.16));
        let pl = pal();
        let p = ui.painter();
        p.rect_filled(
            tile,
            13,
            pl.card
                .lerp_to_gamma(pl.card_hover, hover_t(ui.ctx(), &resp))
                .lerp_to_gamma(pl.accent_soft, t),
        );
        p.rect_stroke(
            tile,
            13,
            Stroke::new(1. + t, pl.border.lerp_to_gamma(pl.accent_text, t)),
            StrokeKind::Inside,
        );
        let c = pos2(tile.left() + 36., tile.center().y);
        p.circle_filled(c, 22., pl.btn.lerp_to_gamma(pl.accent, t));
        draw_ico(p, ico, c, 23., pl.text.lerp_to_gamma(Color32::WHITE, t));
        p.text(
            c + vec2(36., -11.),
            Align2::LEFT_CENTER,
            name,
            bold(17.),
            c_text(),
        );
        p.text(
            c + vec2(36., 12.),
            Align2::LEFT_CENTER,
            note,
            FontId::proportional(13.),
            c_muted(),
        );
        if selected {
            draw_ico(
                p,
                Ico::Check,
                tile.right_top() + vec2(-19., 22.),
                15.,
                pl.accent_text,
            );
        }
        if resp.clicked() && !selected {
            *game = i == 1;
            crate::volume::write_setting("viewer_mode", if *game { "game" } else { "movie" });
        }
    }
}

pub(super) fn theme_tiles(ui: &mut egui::Ui, look: &mut lg::Look) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 117.), Sense::hover());
    let w = (r.width() - 16.) / 2.;
    for (i, theme) in lg::Theme::ALL.into_iter().enumerate() {
        let rect = Rect::from_min_size(r.min + vec2((w + 16.) * i as f32, 0.), vec2(w, r.height()));
        let resp = ui
            .interact(rect, ui.scope_id().with(("theme", i)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, theme.label()));
        let pl = Palette::make(look.with_theme(theme), false);
        let p = ui.painter();
        let on = look.theme() == theme;
        p.rect_filled(rect, 11, pl.bg);
        let rail = Rect::from_min_size(rect.min, vec2(w * 0.29, rect.height()));
        p.rect_filled(
            rail,
            CornerRadius {
                nw: 11,
                sw: 11,
                ..Default::default()
            },
            pl.side,
        );
        for j in 0..3 {
            let y = rail.top() + 16. + j as f32 * 22.;
            if j == 0 {
                p.rect_filled(
                    egui::Rect::from_min_size(
                        pos2(rail.left() + 9., y - 4.),
                        vec2(rail.width() - 18., 16.),
                    ),
                    5,
                    pl.accent_soft,
                );
            }
            p.rect_filled(
                Rect::from_min_size(
                    pos2(rail.left() + 17., y + 2.),
                    vec2(rail.width() * 0.55, 4.),
                ),
                2,
                if j == 0 { pl.accent_text } else { pl.btn_press },
            );
        }
        let x = rail.right() + 16.;
        p.text(
            pos2(x, rect.top() + 24.),
            Align2::LEFT_CENTER,
            theme.label(),
            bold(16.),
            pl.text,
        );
        p.rect_filled(
            Rect::from_min_size(pos2(x, rect.top() + 47.), vec2(w * 0.48, 6.)),
            3,
            pl.btn_press,
        );
        p.rect_filled(
            Rect::from_min_size(pos2(x, rect.top() + 62.), vec2(w * 0.32, 6.)),
            3,
            pl.btn,
        );
        p.rect_filled(
            Rect::from_min_size(pos2(x, rect.top() + 82.), vec2(83., 19.)),
            5,
            pl.accent,
        );
        p.rect_stroke(
            rect,
            11,
            Stroke::new(
                if on { 2. } else { 1. },
                if on || resp.hovered() {
                    pal().accent_text
                } else {
                    c_border()
                },
            ),
            StrokeKind::Inside,
        );
        if on {
            let c = rect.right_top() + vec2(-23., 23.);
            p.circle_filled(c, 11., pl.accent);
            draw_ico(p, Ico::Check, c, 12., Color32::WHITE);
        }
        if resp.clicked() {
            *look = look.with_theme(theme);
        }
    }
}

impl GuiApp {
    pub(super) fn recipients_card(&mut self, ui: &mut egui::Ui) {
        let count = self.book.friends.len();
        if count == 0 {
            self.manual_broadcast = true;
            self.broadcast_target = None;
        }
        if count == 1 && self.broadcast_target.is_none() && !self.manual_broadcast {
            self.broadcast_target = Some(self.book.friends[0].id);
        }
        let selected = self
            .broadcast_target
            .and_then(|id| self.book.friends.iter().find(|f| f.id == id));
        let title = if self.manual_broadcast {
            "По коду"
        } else {
            selected.map_or("Выберите друга", |f| f.name.as_str())
        };
        let mut target = self.broadcast_target;
        let mut manual = self.manual_broadcast;
        section_pad(ui, 12, |ui| {
            ui.horizontal(|ui| {
                ui.add_space(3.);
                let (icon, _) = ui.allocate_exact_size(vec2(35., 40.), Sense::hover());
                draw_ico(
                    ui.painter(),
                    if manual { Ico::Copy } else { Ico::Friends },
                    icon.center(),
                    23.,
                    pal().accent_text,
                );
                ui.label(RichText::new("Кому").font(bold(16.)));
                ui.add_space(12.);
                egui::ComboBox::from_id_salt("recipient")
                    .width((ui.available_width() * 0.52).min(380.))
                    .height(290.)
                    .truncate()
                    .selected_text(RichText::new(title).font(bold(15.)))
                    .show_ui(ui, |ui| {
                        if ui.selectable_label(manual, "По коду").clicked() {
                            manual = true;
                            target = None;
                        }
                        ui.separator();
                        let now = unix_now();
                        let online = |id| {
                            friends::is_online(self.friend_last_seen.get(&id).copied(), now, count)
                        };
                        let mut people = self.book.friends.iter().collect::<Vec<_>>();
                        people.sort_by_key(|f| (!online(f.id), f.name.to_lowercase()));
                        for f in people {
                            let status = if online(f.id) {
                                "в сети"
                            } else {
                                "не в сети"
                            };
                            if ui
                                .selectable_label(
                                    !manual && target == Some(f.id),
                                    format!("{}  ·  {status}", source::ellipsize(&f.name, 28)),
                                )
                                .clicked()
                            {
                                target = Some(f.id);
                                manual = false;
                            }
                        }
                    });
                if manual {
                    ui.label(
                        RichText::new("Код появится после запуска")
                            .color(c_muted())
                            .size(13.),
                    );
                } else if let Some(id) = target {
                    let on = friends::is_online(
                        self.friend_last_seen.get(&id).copied(),
                        unix_now(),
                        count,
                    );
                    ui.label(
                        RichText::new(if on {
                            "●  В сети"
                        } else {
                            "Не в сети  ·  приглашение на 15 мин"
                        })
                        .size(13.)
                        .color(if on { c_green() } else { c_muted() }),
                    );
                } else {
                    ui.label(
                        RichText::new("Или выберите «По коду»")
                            .size(13.)
                            .color(c_muted()),
                    );
                }
            });
        });
        if target != self.broadcast_target || manual != self.manual_broadcast {
            self.broadcast_target = target;
            self.manual_broadcast = manual;
            self.start_error = None;
        }
    }
}
