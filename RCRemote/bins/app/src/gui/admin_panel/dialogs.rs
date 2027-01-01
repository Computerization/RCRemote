use super::api::{Command, Policy, Relay, Versions};
use super::material::{self, Action, DialogFocus};
use crate::tr;
use eframe::egui::{self, Context, Ui};
use reqwest::Method;
use serde_json::{json, Value};

pub(super) enum Event {
    Stay,
    Close,
    Submit(Command),
    Versions,
}

pub(super) struct Editor {
    title: String,
    form: Form,
    pub success: &'static str,
    pub error: Option<String>,
    danger: bool,
    focus: DialogFocus,
}

enum Form {
    Confirm {
        description: String,
        label: &'static str,
        command: Command,
    },
    Policy {
        original: Policy,
        values: Policy,
        presets: String,
        vip_ids: String,
    },
    Relay {
        original: Value,
        values: Box<Relay>,
    },
    Queue {
        id: String,
        installed: Option<String>,
        selected: Option<String>,
        releases: Option<Versions>,
    },
}

impl Editor {
    pub(super) fn confirm(
        title: impl Into<String>,
        description: impl Into<String>,
        label: &'static str,
        command: Command,
        success: &'static str,
    ) -> Self {
        Self {
            title: title.into(),
            form: Form::Confirm {
                description: description.into(),
                label,
                command,
            },
            success,
            error: None,
            danger: false,
            focus: DialogFocus::default(),
        }
    }

    pub(super) fn dangerous(mut self) -> Self {
        self.danger = true;
        self
    }

    pub(super) fn policy(policy: &Policy) -> Self {
        Self {
            title: tr!("编辑组织策略", "Edit organization policy").into(),
            form: Form::Policy {
                original: policy.clone(),
                values: policy.clone(),
                presets: super::views::presets(policy),
                vip_ids: policy.vip_github_users.join(", "),
            },
            success: tr!("已保存组织策略。", "Organization policy saved."),
            error: None,
            danger: false,
            focus: DialogFocus::default(),
        }
    }

    pub(super) fn relay(name: &str, relay: &Relay) -> Self {
        Self {
            title: format!("{}  {name}", tr!("节点设置", "Relay settings")),
            form: Form::Relay {
                original: relay_patch(relay),
                values: Box::new(relay.clone()),
            },
            success: tr!("已保存节点设置。", "Relay settings saved."),
            error: None,
            danger: false,
            focus: DialogFocus::default(),
        }
    }

    pub(super) fn queue(name: &str, relay: &Relay) -> Self {
        Self {
            title: format!("{}  {name}", tr!("安排节点更新", "Schedule relay update")),
            form: Form::Queue {
                id: relay.node.id.clone(),
                installed: relay.version.clone(),
                releases: None,
                selected: None,
            },
            success: tr!(
                "已安排更新。节点空闲时将安装。",
                "Update scheduled. The relay will install it when idle."
            ),
            error: None,
            danger: false,
            focus: DialogFocus::default(),
        }
    }

    pub(super) fn show_versions(&mut self, versions: Versions) {
        if let Form::Queue { releases, .. } = &mut self.form {
            *releases = Some(versions);
        }
    }

    pub(super) fn finish_removal(&mut self, confirmation: String) {
        let Form::Confirm {
            label,
            description,
            command,
        } = &mut self.form
        else {
            return;
        };
        command.path.pop();
        command.prepare_removal = false;
        command.body = Some(json!({ "confirmation": confirmation }));
        self.title = tr!("永久移除中继  2/2", "Permanently remove relay  2/2").into();
        self.danger = true;
        *label = tr!("永久移除", "Remove permanently");
        *description = format!(
            "{}\n{}",
            command.path.get(1).map_or("", String::as_str),
            tr!("确认清理此节点上的 RCRemote 程序、配置和密钥？提交后节点停止接收新会话，并等待现有会话结束。", "Remove RCRemote, its configuration, and its key from this relay? The relay will stop accepting new sessions and wait for current sessions to finish.")
        );
    }

    pub(super) fn draw(&mut self, ctx: &Context, busy: bool) -> Event {
        let initial_focus = self.focus.open(ctx);
        let result = material::modal(egui::Id::new("organization-management-edit")).show(ctx, |ui| {
            material::configure(ui);
            ui.set_width(material::modal_width(ctx, 520.0));
            material::heading(ui, self.title.as_str(), 23.0);
            ui.add_space(4.0);
            let mut event = Event::Stay;
            let mut label = tr!("保存", "Save");
            let mut can_submit = true;
            egui::ScrollArea::vertical()
                .id_salt("editor-body")
                .max_height((ctx.screen_rect().height() - 156.0).clamp(36.0, 460.0))
                .show(ui, |ui| {
                    ui.add_enabled_ui(!busy, |ui| match &mut self.form {
                        Form::Confirm { description, label: action_label, .. } => {
                            ui.label(description.as_str());
                            label = action_label;
                        }
                        Form::Policy { values, presets, vip_ids, .. } => {
                            material::supporting(ui, tr!("设置应用于新的中继带宽申请。", "Settings apply to new relay bandwidth requests."));
                            ui.push_id("relay-policy-fields", |ui| {
                                number(ui, tr!("带宽准入上限 (%)", "Bandwidth admission limit (%)"), &mut values.admission_percent);
                                number(ui, tr!("预留余量 (%)", "Reserved headroom (%)"), &mut values.headroom_percent);
                                field(ui, tr!("码率档位 (Mbps)", "Bitrate presets (Mbps)"), presets);
                            });
                            ui.collapsing(tr!("VIP 成员 GitHub ID", "VIP member GitHub IDs"), |ui| {
                                let field_label = material::supporting(ui, tr!("用逗号分隔 ID", "Separate IDs with commas"));
                                ui.add(egui::TextEdit::multiline(vip_ids)
                                    .desired_rows(2).desired_width(ui.available_width()).margin(egui::Margin::same(8)))
                                    .labelled_by(field_label.id);
                            });
                        }
                        Form::Relay { values, .. } => relay_fields(ui, values),
                        Form::Queue { installed, selected, releases, .. } => {
                            label = tr!("安排更新", "Schedule update");
                            let current = installed.as_deref().unwrap_or("—");
                            material::detail(ui, tr!("已安装版本", "Installed version"), current);
                            if let Some(releases) = releases {
                                let current = rcremote::relay_update::stable_version(current);
                                let mut count = 0;
                                for release in &releases.versions {
                                    let version = rcremote::relay_update::stable_version(&release.version);
                                    if version.is_none() || current.is_some_and(|current| version <= Some(current)) {
                                        continue;
                                    }
                                    count += 1;
                                    let label = format!("v{}  {}", release.version,
                                        release.published_at.split('T').next().unwrap_or_default());
                                    if material::selectable(ui, &label, selected.as_ref() == Some(&release.version), ui.available_width()).clicked() {
                                        *selected = Some(release.version.clone());
                                    }
                                    if selected.as_ref() == Some(&release.version) {
                                        if let Some(notes) = &release.notes {
                                            ui.collapsing(tr!("发行说明", "Release notes"), |ui| { ui.label(notes); });
                                        }
                                    }
                                }
                                if count == 0 {
                                    ui.label(tr!("没有比已安装版本更新的正式版本。", "No stable release is newer than the installed version."));
                                }
                            }
                            if material::secondary(ui, tr!("查询正式版本", "Check stable releases")).clicked() {
                                event = Event::Versions;
                            }
                            can_submit = selected.is_some();
                        }
                    });
                    if let Some(error) = &self.error {
                        material::notice(ui, error, true);
                    }
                    if busy {
                        ui.horizontal_wrapped(|ui| {
                            ui.spinner();
                            ui.label(tr!("等待组织服务响应", "Waiting for the organization service"));
                        });
                    }
                });
            ui.add_space(4.0);
            ui.separator();
            material::dialog_actions(ui, |ui| {
                let action = if self.danger { Action::Danger } else { Action::Primary };
                if material::button(ui, label, action, !busy && can_submit).clicked() {
                    match self.command() {
                        Ok(command) => event = Event::Submit(command),
                        Err(message) => self.error = Some(message.into()),
                    }
                }
                let cancel = material::button(ui, tr!("取消", "Cancel"), Action::Text, !busy);
                if initial_focus {
                    cancel.request_focus();
                }
                if cancel.clicked() {
                    event = Event::Close;
                }
            });
            event
        });
        let allow_backdrop = matches!(&self.form, Form::Confirm { .. });
        if matches!(&result.inner, Event::Close)
            || (!busy
                && (allow_backdrop || !result.backdrop_response.clicked())
                && result.should_close())
        {
            self.focus.restore(ctx);
            return Event::Close;
        }
        result.inner
    }

    fn command(&self) -> Result<Command, &'static str> {
        match &self.form {
            Form::Confirm { command, .. } => Ok(Command {
                method: command.method.clone(),
                path: command.path.clone(),
                body: command.body.clone(),
                prepare_removal: command.prepare_removal,
            }),
            Form::Policy {
                original,
                values,
                presets,
                vip_ids,
            } => {
                let presets_kbps = split_list(presets)
                    .map(parse_mbps)
                    .collect::<Option<Vec<_>>>();
                let Some(presets_kbps) = presets_kbps.filter(|items| !items.is_empty()) else {
                    return Err(tr!(
                        "请输入有效的 Mbps 档位，用逗号分隔，最多三位小数。",
                        "Enter comma-separated Mbps presets with up to three decimal places."
                    ));
                };
                let vip_ids: Vec<_> = split_list(vip_ids).collect();
                let body = changes(
                    json!({
                        "admission_percent": values.admission_percent,
                        "headroom_percent": values.headroom_percent,
                        "presets_kbps": presets_kbps,
                        "vip_github_users": vip_ids,
                    }),
                    &json!({
                        "admission_percent": original.admission_percent,
                        "headroom_percent": original.headroom_percent,
                        "presets_kbps": original.presets_kbps,
                        "vip_github_users": original.vip_github_users,
                    }),
                )?;
                Ok(Command::new(Method::PATCH, &["policy"], Some(body)))
            }
            Form::Relay { original, values } => {
                let body = changes(relay_patch(values), original)?;
                Ok(Command::new(
                    Method::PATCH,
                    &["relays", &values.node.id],
                    Some(body),
                ))
            }
            Form::Queue { id, selected, .. } => {
                let version = selected
                    .as_deref()
                    .ok_or(tr!("请选择版本。", "Choose a release."))?;
                Ok(Command::new(
                    Method::POST,
                    &["relay-updates", id],
                    Some(json!({ "version": version })),
                ))
            }
        }
    }
}

fn changes(mut updated: Value, original: &Value) -> Result<Value, &'static str> {
    let fields = updated
        .as_object_mut()
        .expect("management patches are objects");
    fields.retain(|key, value| original.get(key) != Some(value));
    if let Some(display) = fields.get_mut("display").and_then(Value::as_object_mut) {
        display.retain(|key, value| original["display"].get(key) != Some(value));
    }
    if fields.is_empty() {
        return Err(tr!("没有需要保存的改动。", "There are no changes to save."));
    }
    Ok(updated)
}

fn relay_patch(relay: &Relay) -> Value {
    let node = &relay.node;
    let display = &node.display;
    let mut body = json!({
        "enabled": relay.enabled, "allow_updates": relay.allow_updates,
        "ingress_mbps": relay.ingress_mbps, "egress_mbps": relay.egress_mbps,
        "capacity": relay.capacity, "priority": relay.priority,
        "country": node.country.trim(), "city": node.city.trim(), "region": node.region.trim(),
        "display": {
            "name_zh": display.name_zh.trim(), "name_en": display.name_en.trim(),
            "city_en": display.city_en.trim(), "large_region": display.large_region.trim(),
        },
    });
    if let Some(sequence) = display.sequence {
        body["display"]["sequence"] = json!(sequence);
    }
    body
}

fn split_list(input: &str) -> impl Iterator<Item = &str> {
    input
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | '，'))
        .filter(|value| !value.is_empty())
}

fn parse_mbps(value: &str) -> Option<u32> {
    let (integer, fraction) = value.split_once('.').unwrap_or((value, ""));
    if !integer.bytes().all(|digit| digit.is_ascii_digit())
        || fraction.len() > 3
        || !fraction.bytes().all(|digit| digit.is_ascii_digit())
    {
        return None;
    }
    let integer = integer.parse::<u32>().ok()?.checked_mul(1000)?;
    let fraction = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<u32>().ok()? * 10u32.pow(3 - fraction.len() as u32)
    };
    integer.checked_add(fraction)
}

fn relay_fields(ui: &mut Ui, relay: &mut Relay) {
    ui.checkbox(&mut relay.enabled, tr!("接受新会话", "Accept new sessions"));
    ui.checkbox(
        &mut relay.allow_updates,
        tr!("允许托管更新", "Allow managed updates"),
    );
    ui.push_id("relay-capacity-fields", |ui| {
        number(
            ui,
            tr!("入口带宽 (Mbps)", "Ingress (Mbps)"),
            &mut relay.ingress_mbps,
        );
        number(
            ui,
            tr!("出口带宽 (Mbps)", "Egress (Mbps)"),
            &mut relay.egress_mbps,
        );
        number(
            ui,
            tr!("配置会话容量", "Configured room capacity"),
            &mut relay.capacity,
        );
        number(
            ui,
            tr!("调度优先级", "Scheduling priority"),
            &mut relay.priority,
        );
    });
    ui.collapsing(tr!("名称和位置", "Name and location"), |ui| {
        let node = &mut relay.node;
        ui.push_id("relay-display-fields", |ui| {
            field(
                ui,
                tr!("国家或地区代码", "Country or territory code"),
                &mut node.country,
            );
            field(ui, tr!("城市", "City"), &mut node.city);
            field(ui, tr!("调度区域", "Scheduling region"), &mut node.region);
            field(
                ui,
                tr!("中文名称", "Chinese name"),
                &mut node.display.name_zh,
            );
            field(
                ui,
                tr!("英文名称", "English name"),
                &mut node.display.name_en,
            );
            field(
                ui,
                tr!("英文城市名", "English city"),
                &mut node.display.city_en,
            );
            field(
                ui,
                tr!("大区名称", "Display region"),
                &mut node.display.large_region,
            );
            let mut sequence = node.display.sequence.map_or(0, std::num::NonZeroU16::get);
            let min = u16::from(sequence > 0);
            control(ui, tr!("显示顺序", "Display order"), |ui| {
                ui.add(egui::DragValue::new(&mut sequence).range(min..=u16::MAX))
            });
            node.display.sequence = std::num::NonZeroU16::new(sequence);
        });
    });
}

fn field(ui: &mut Ui, label: &str, value: &mut String) {
    control(ui, label, |ui| {
        ui.add(
            egui::TextEdit::singleline(value)
                .desired_width(ui.available_width())
                .margin(egui::Margin::symmetric(10, 7)),
        )
    });
}

fn number<T: egui::emath::Numeric>(ui: &mut Ui, label: &str, value: &mut T) {
    control(ui, label, |ui| ui.add(egui::DragValue::new(value)));
}

fn control(ui: &mut Ui, label: &str, draw: impl FnOnce(&mut Ui) -> egui::Response) {
    if ui.available_width() < 350.0 {
        let label = material::supporting(ui, label);
        draw(ui).labelled_by(label.id);
    } else {
        let width = (ui.available_width() * 0.43).min(212.0);
        ui.horizontal_top(|ui| {
            let label = ui
                .allocate_ui_with_layout(
                    egui::vec2(width, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(width);
                        material::supporting(ui, label)
                    },
                )
                .inner;
            draw(ui).labelled_by(label.id);
        });
    }
}
