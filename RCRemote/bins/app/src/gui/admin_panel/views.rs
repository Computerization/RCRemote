use super::api::{Command, Data, Device, Page, Policy, Relay, RelayUpdate, User};
use super::material::{self, Action};
use super::{Editor, Query, Tab};
use crate::tr;
use eframe::egui::{self, Ui};
use reqwest::Method;
use serde_json::{json, Value};

#[derive(Default)]
pub(super) struct Interaction {
    pub editor: Option<Editor>,
    pub page: Option<u64>,
    pub before: Option<Option<i64>>,
    pub search: Option<String>,
}

pub(super) fn show(ui: &mut Ui, tab: Tab, data: &Data, account: u64, query: &Query) -> Interaction {
    let mut result = Interaction::default();
    match data {
        Data::Overview(data, updates) => match tab {
            Tab::Overview => {
                material::supporting(ui, format!("Hub v{}", data.version));
                ui.add_space(6.0);
                metrics(
                    ui,
                    [
                        (
                            tr!("在线成员", "Members online"),
                            format!("{}/{}", data.totals.users.online, data.totals.users.total),
                        ),
                        (
                            tr!("在线设备", "Devices online"),
                            format!(
                                "{}/{}",
                                data.totals.devices.online, data.totals.devices.total
                            ),
                        ),
                        (tr!("会话", "Sessions"), data.sessions.len().to_string()),
                        (
                            tr!("健康中继", "Healthy relays"),
                            format!(
                                "{}/{}",
                                data.relays.iter().filter(|relay| relay.healthy).count(),
                                data.relays.len()
                            ),
                        ),
                    ],
                );
                ui.add_space(16.0);
                material::heading(
                    ui,
                    tr!("最近的管理操作", "Recent administrative activity"),
                    19.0,
                );
                empty(ui, data.audit.is_empty());
                for (index, entry) in data.audit.iter().enumerate() {
                    row(ui, ("audit", index), status(&entry.action), |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(&entry.actor);
                            if !entry.target.is_empty() {
                                ui.label(&entry.target);
                            }
                            if !entry.node.is_empty() {
                                ui.label(&entry.node);
                            }
                            material::supporting(ui, age(entry.unix_time));
                        });
                    });
                }
            }
            Tab::Sessions => {
                empty(ui, data.sessions.is_empty());
                for session in &data.sessions {
                    row(
                        ui,
                        &session.id,
                        &format!("{} → {}", session.controller, session.host),
                        |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(status(&session.state));
                                ui.label(status(&session.route));
                                if let Some(relay) = &session.relay_id {
                                    ui.label(relay);
                                }
                                if let Some(rate) = session.bitrate_kbps {
                                    ui.label(format!("{} Mbps", mbps(rate)));
                                }
                                if let Some(seconds) = session.duration_seconds {
                                    ui.label(format!("{}:{:02}", seconds / 60, seconds % 60));
                                }
                            });
                            let label = tr!("断开会话", "End session");
                            if material::secondary(ui, label).clicked() {
                                result.editor = Some(
                                    Editor::confirm(
                                        label,
                                        format!("{} → {}", session.controller, session.host),
                                        label,
                                        Command::new(
                                            Method::DELETE,
                                            &["sessions", &session.id],
                                            None,
                                        ),
                                        tr!("已断开远程会话。", "Remote session ended."),
                                    )
                                    .dangerous(),
                                );
                            }
                        },
                    );
                }
            }
            Tab::Relays => {
                empty(ui, data.relays.is_empty());
                for relay in &data.relays {
                    relay_row(ui, relay, updates, &mut result);
                }
            }
            Tab::Policy => policy(ui, &data.policy, &mut result),
            _ => {}
        },
        Data::Users(page) => {
            pagination(ui, page, &mut result);
            for user in &page.items {
                user_row(ui, user, account, &mut result);
            }
        }
        Data::Devices(page) => {
            pagination(ui, page, &mut result);
            for device in &page.items {
                device_row(ui, device, &mut result);
            }
        }
        Data::Usage(usage) => {
            let label = if usage.enabled {
                tr!("关闭诊断采集", "Disable diagnostics")
            } else {
                tr!("开启诊断采集", "Enable diagnostics")
            };
            let collection = if usage.enabled {
                tr!("诊断采集已开启", "Diagnostics enabled")
            } else {
                tr!("诊断采集已关闭", "Diagnostics disabled")
            };
            row(ui, "diagnostics-collection", collection, |ui| {
                material::supporting(
                    ui,
                    format!(
                        "{} {} {}",
                        tr!("保留", "Retained for"),
                        usage.retention_days,
                        tr!("天", "days")
                    ),
                );
                ui.horizontal_wrapped(|ui| {
                    if material::secondary(ui, label).clicked() {
                        result.editor = Some(Editor::confirm(label,
                            tr!("更改组织设备的诊断采集设置。", "Change diagnostics collection for organization devices."), label,
                            Command::new(Method::POST, &["telemetry"], Some(json!({ "enabled": !usage.enabled }))),
                            tr!("已更新诊断采集设置。", "Diagnostics settings updated.")));
                    }
                    let clear = tr!("清空诊断数据", "Clear diagnostics");
                    if material::secondary(ui, clear).clicked() {
                        result.editor = Some(Editor::confirm(clear,
                            tr!("永久清除 Hub 中已保存的组织诊断、编解码器报告和日志。", "Permanently erase stored organization diagnostics, codec reports, and logs."), clear,
                            Command::new(Method::POST, &["telemetry"], Some(json!({ "clear": true }))),
                            tr!("已清空诊断数据。", "Diagnostics cleared.")).dangerous());
                    }
                });
            });
            if usage.truncated {
                material::notice(
                    ui,
                    tr!(
                        "结果已截断，请缩短时间范围。",
                        "Results are truncated. Choose a shorter period."
                    ),
                    false,
                );
            }
            empty(ui, usage.rows.is_empty());
            for (index, sample) in usage.rows.iter().enumerate() {
                row(
                    ui,
                    index,
                    &format!(
                        "{}  {}  {}",
                        value(sample, "codec").to_uppercase(),
                        value(sample, "platform"),
                        value(sample, "version")
                    ),
                    |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(age(sample["hour"].as_u64().unwrap_or_default()));
                            ui.label(status(sample["role"].as_str().unwrap_or_default()));
                            ui.label(status(sample["route"].as_str().unwrap_or_default()));
                            ui.label(format!(
                                "{} FPS  {} ms  {} kbps",
                                value(sample, "fps"),
                                value(sample, "rtt_ms"),
                                value(sample, "kbps")
                            ));
                            ui.label(format!(
                                "{} {}  {} {}",
                                value(sample, "samples"),
                                tr!("样本", "samples"),
                                value(sample, "drops"),
                                tr!("丢帧", "drops")
                            ));
                        });
                    },
                );
            }
        }
        Data::Reports(codecs, logs) => {
            material::heading(ui, tr!("编解码器报告", "Codec reports"), 19.0);
            if codecs.truncated {
                ui.label(tr!(
                    "仅显示最近的 100 条报告。",
                    "Showing the latest 100 reports."
                ));
            }
            empty(ui, codecs.rows.is_empty());
            for report in &codecs.rows {
                let data = &report.report;
                ui.horizontal_wrapped(|ui| {
                    ui.strong(format!("{:?}", data.codec).to_uppercase());
                    ui.label(format!(
                        "{}  v{}  {}",
                        report.device,
                        report.version,
                        age(report.at)
                    ));
                    ui.label(format!(
                        "{:?}  {:?}  {} ms",
                        data.stage, data.result, data.elapsed_ms
                    ));
                    if let Some(error) = data.native_error {
                        ui.monospace(format!("0x{error:08X}"));
                    }
                    if let Some(fallback) = data.next_codec {
                        ui.label(format!("{} {fallback:?}", tr!("回退到", "Fallback to")));
                    }
                });
            }
            ui.add_space(12.0);
            material::heading(ui, tr!("设备日志", "Device logs"), 19.0);
            empty(ui, logs.rows.is_empty());
            ui.horizontal_wrapped(|ui| {
                if query.before.is_some()
                    && material::secondary(ui, tr!("最新日志", "Latest logs")).clicked()
                {
                    result.before = Some(None);
                }
                if let Some(cursor) = logs
                    .next_before
                    .as_ref()
                    .and_then(|value| value.parse().ok())
                {
                    if material::secondary(ui, tr!("更早日志", "Older logs")).clicked() {
                        result.before = Some(Some(cursor));
                    }
                }
            });
            for log in &logs.rows {
                ui.push_id(&log.batch.id, |ui| {
                    ui.collapsing(
                        format!(
                            "{}  v{}  {}  {}",
                            log.device,
                            log.version,
                            age(log.received_at),
                            log.batch.events.len()
                        ),
                        |ui| {
                            for event in &log.batch.events {
                                let fields = event
                                    .fields
                                    .iter()
                                    .map(|(name, value)| format!("{name}={value}"))
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                ui.label(format!(
                                    "{}  {}:{}  ×{}",
                                    event.template, event.module, event.line, event.count
                                ));
                                if !fields.is_empty() {
                                    ui.monospace(fields);
                                }
                            }
                            if log.batch.omitted > 0 {
                                ui.label(format!(
                                    "{} {} {}",
                                    tr!("另有", "Omitted"),
                                    log.batch.omitted,
                                    tr!("条事件未上报", "events")
                                ));
                            }
                        },
                    );
                });
            }
        }
    }
    result
}

fn user_row(ui: &mut Ui, user: &User, account: u64, result: &mut Interaction) {
    let id = user.github_id.as_str();
    let name = if user.login.is_empty() {
        id
    } else {
        &user.login
    };
    row(ui, id, name, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("GitHub {id}"));
            ui.label(status(&user.role));
            ui.strong(status(&user.status));
            if user.administrator {
                ui.label(tr!("管理员", "Administrator"));
            }
            ui.label(format!(
                "{} {}/{}",
                tr!("在线设备", "Devices online"),
                user.online_device_count,
                user.device_count
            ));
        });
        ui.horizontal_wrapped(|ui| {
            if material::secondary(ui, tr!("查看设备", "View devices")).clicked() {
                result.search = Some(id.into());
            }
            if user.role == "owner" { return }
            let self_edit = id.parse() == Ok(account);
            let vip = user.role == "vip";
            let label = if vip { tr!("移除 VIP", "Remove VIP") } else { tr!("设为 VIP", "Make VIP") };
            if material::button(ui, label, Action::Text, vip || !self_edit).clicked() {
                let role = if vip { "member" } else { "vip" };
                result.editor = Some(Editor::confirm(label, name, label,
                    Command::new(Method::PATCH, &["users", id], Some(json!({ "role": role }))),
                    tr!("已更新成员权限。", "Member role updated.")));
            }
            let suspended = user.status == "suspended";
            let label = if suspended { tr!("恢复访问", "Restore access") } else { tr!("停用账号", "Suspend account") };
            if material::secondary(ui, label).clicked() {
                let description = if suspended { name.to_owned() } else {
                    format!("{name}\n{}", tr!("该成员的远程会话将结束，设备将在恢复访问后重新获准连接。", "This member's sessions will end. Registered devices can connect again when access is restored."))
                };
                let editor = Editor::confirm(label, description, label,
                    Command::new(Method::PATCH, &["users", id], Some(json!({ "status": if suspended { "active" } else { "suspended" } }))),
                    tr!("已更新成员访问状态。", "Member access updated."));
                result.editor = Some(if suspended { editor } else { editor.dangerous() });
            }
        });
    });
}

fn device_row(ui: &mut Ui, device: &Device, result: &mut Interaction) {
    let id = device.id.as_str();
    let name = if device.name.is_empty() {
        id
    } else {
        &device.name
    };
    row(ui, id, name, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.strong(if device.boot_only {
                tr!("等待系统登录", "Waiting for system sign-in")
            } else {
                status(&device.status)
            });
            ui.label(&device.login);
            ui.label(format!("GitHub {}", device.github_id));
            if let Some(version) = &device.version {
                ui.label(format!("v{version}"));
            }
        });
        ui.horizontal_wrapped(|ui| {
            let label = tr!("断开会话", "End sessions");
            if material::button(ui, label, Action::Text, device.online && !device.boot_only)
                .clicked()
            {
                result.editor = Some(
                    Editor::confirm(
                        label,
                        name,
                        label,
                        Command::new(Method::POST, &["devices", id, "disconnect"], None),
                        tr!("已断开设备的远程会话。", "Device sessions ended."),
                    )
                    .dangerous(),
                );
            }
            let label = tr!("撤销设备授权", "Revoke device");
            if material::secondary(ui, label).clicked() {
                result.editor = Some(
                    Editor::confirm(
                        label,
                        format!(
                            "{name}\n{}",
                            tr!(
                                "设备必须重新登录组织才能恢复访问。",
                                "This device must sign in again to restore access."
                            )
                        ),
                        label,
                        Command::new(Method::DELETE, &["devices", id], None),
                        tr!("已撤销设备授权。", "Device access revoked."),
                    )
                    .dangerous(),
                );
            }
        });
    });
}

fn relay_row(ui: &mut Ui, relay: &Relay, updates: &[RelayUpdate], result: &mut Interaction) {
    let node = &relay.node;
    let display = tr!(node.display.name_zh.as_str(), node.display.name_en.as_str());
    let name = if display.is_empty() {
        &node.id
    } else {
        display
    };
    row(ui, &node.id, name, |ui| {
        let health = if !relay.enabled {
            tr!("暂停接入", "Paused")
        } else if relay.healthy {
            tr!("健康", "Healthy")
        } else {
            tr!("离线", "Offline")
        };
        ui.horizontal_wrapped(|ui| {
            ui.strong(health);
            ui.label(format!(
                "{}/{} {}",
                relay.occupied_rooms,
                relay.effective_room_capacity,
                tr!("会话", "sessions")
            ));
            if let Some(version) = &relay.version {
                ui.label(format!("v{version}"));
            }
            if !node.city.is_empty() {
                ui.label(&node.city);
            }
        });
        if let Some(removal) = &relay.removal_state {
            ui.label(format!(
                "{}  {}",
                tr!("中继移除", "Relay removal"),
                status(removal)
            ));
            if let Some(detail) = &relay.removal_detail {
                ui.label(detail);
            }
        }
        let update = updates.iter().find(|update| update.node == node.id);
        if let Some(update) = update {
            ui.label(format!(
                "{} v{}  {}",
                tr!("更新", "Update"),
                update.version,
                status(&update.state)
            ));
            if let Some(detail) = &update.detail {
                ui.label(detail);
            }
        }
        ui.collapsing(tr!("节点详情", "Relay details"), |ui| {
            material::detail(ui, tr!("节点 ID", "Relay ID"), &node.id);
            material::detail(ui, tr!("地址", "Address"), &node.address);
            material::detail(ui, tr!("调度区域", "Scheduling region"), &node.region);
            material::detail(
                ui,
                tr!("入口带宽", "Ingress"),
                &format!("{} Mbps", relay.ingress_mbps),
            );
            material::detail(
                ui,
                tr!("出口带宽", "Egress"),
                &format!("{} Mbps", relay.egress_mbps),
            );
            if let Some(capacity) = relay.node_capacity {
                ui.label(format!(
                    "{} {capacity}",
                    tr!("节点上报容量", "Reported capacity")
                ));
            }
            if let Some(probe) = relay.probe.as_object() {
                for (field, reading) in probe {
                    if !reading.is_null() {
                        ui.label(format!("{field}  {reading}"));
                    }
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            if material::secondary(ui, tr!("节点设置", "Settings")).clicked() {
                result.editor = Some(Editor::relay(name, relay));
            }
            let label = if relay.enabled { tr!("暂停新连接", "Pause new sessions") } else { tr!("恢复接入", "Resume admission") };
            if material::button(ui, label, Action::Text, relay.removal_state.is_none()).clicked() {
                result.editor = Some(Editor::confirm(label, name, label,
                    Command::new(Method::PATCH, &["relays", &node.id], Some(json!({ "enabled": !relay.enabled }))),
                    tr!("已更新中继接入状态。", "Relay admission updated.")));
            }
            if relay.allow_updates && material::secondary(ui, tr!("安排更新", "Schedule update")).clicked() {
                result.editor = Some(Editor::queue(name, relay));
            }
            if let Some(update) = update.filter(|update| matches!(update.state.as_str(), "queued" | "waiting_for_idle" | "downloading")) {
                let label = tr!("取消更新", "Cancel update");
                if material::secondary(ui, label).clicked() {
                    result.editor = Some(Editor::confirm(label, format!("{name}  v{}", update.version), label,
                        Command::new(Method::DELETE, &["relay-updates", &node.id], None),
                        tr!("已取消中继更新。", "Relay update cancelled.")));
                }
            }
            if relay.removal_ready && material::secondary(ui, tr!("移除节点", "Remove relay")).clicked() {
                let mut command = Command::new(Method::POST, &["relays", &node.id, "removal", "prepare"], None);
                command.prepare_removal = true;
                result.editor = Some(Editor::confirm(tr!("移除中继  1/2", "Remove relay  1/2"),
                    format!("{name}\n{}", tr!("节点将在空闲后清理 RCRemote 程序、配置和密钥。", "RCRemote, its configuration, and its key will be removed from the relay when it is idle.")),
                    tr!("继续确认", "Continue"), command,
                    tr!("已安排中继清理。", "Relay removal scheduled.")));
            }
        });
    });
}

fn policy(ui: &mut Ui, policy: &Policy, result: &mut Interaction) {
    material::surface(16).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        for (label, value) in [
            (
                tr!("带宽准入上限", "Bandwidth admission limit"),
                format!("{}%", policy.admission_percent),
            ),
            (
                tr!("预留余量", "Reserved headroom"),
                format!("{}%", policy.headroom_percent),
            ),
            (
                tr!("普通成员码率上限", "Member bitrate limit"),
                format!("{} Mbps", mbps(policy.member_max_kbps)),
            ),
            (
                tr!("VIP 码率上限", "VIP bitrate limit"),
                format!("{} Mbps", mbps(policy.vip_max_kbps)),
            ),
            (
                tr!("码率档位 (Mbps)", "Bitrate presets (Mbps)"),
                presets(policy),
            ),
            (
                tr!("所有者 GitHub ID", "Owner GitHub ID"),
                policy
                    .owner_github_user
                    .clone()
                    .unwrap_or_else(|| "—".into()),
            ),
            (
                tr!("VIP 成员数", "VIP members"),
                policy.vip_github_users.len().to_string(),
            ),
        ] {
            material::detail(ui, label, &value);
        }
        ui.add_space(8.0);
        if material::button(ui, tr!("编辑策略", "Edit policy"), Action::Primary, true).clicked()
        {
            result.editor = Some(Editor::policy(policy));
        }
    });
}

fn metrics(ui: &mut Ui, items: [(&str, String); 4]) {
    let width = ui.available_width();
    let columns = if width >= 640.0 {
        4
    } else if width >= 310.0 {
        2
    } else {
        1
    };
    let card_width = (width - ui.spacing().item_spacing.x * (columns - 1) as f32) / columns as f32;
    for group in items.chunks(columns) {
        ui.horizontal_top(|ui| {
            for (label, value) in group {
                ui.allocate_ui_with_layout(
                    egui::vec2(card_width, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(card_width);
                        material::surface(12).show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.set_min_height(66.0);
                            material::supporting(ui, *label);
                            material::heading(ui, value.as_str(), 24.0);
                        });
                    },
                );
            }
        });
    }
}

fn row(ui: &mut Ui, id: impl std::hash::Hash, title: &str, content: impl FnOnce(&mut Ui)) {
    ui.push_id(id, |ui| {
        material::surface(12).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            material::heading(ui, title, 17.0);
            content(ui);
        });
        ui.add_space(6.0);
    });
}

fn pagination<T>(ui: &mut Ui, page: &Page<T>, result: &mut Interaction) {
    ui.horizontal_wrapped(|ui| {
        let page_count = page.total.div_ceil(page.page_size.max(1)).max(1);
        ui.label(format!(
            "{} {}  {} / {}",
            page.total,
            tr!("项", "items"),
            page.page,
            page_count
        ));
        if material::button(ui, tr!("上一页", "Previous"), Action::Text, page.page > 1).clicked()
        {
            result.page = Some(page.page.saturating_sub(1).min(page_count));
        }
        if material::button(
            ui,
            tr!("下一页", "Next"),
            Action::Text,
            page.page < page_count,
        )
        .clicked()
        {
            result.page = Some(page.page + 1);
        }
    });
    empty(ui, page.items.is_empty());
}

fn empty(ui: &mut Ui, is_empty: bool) {
    if is_empty {
        material::notice(ui, tr!("暂无记录。", "No records to display."), false);
    }
}

pub(super) fn presets(policy: &Policy) -> String {
    policy
        .presets_kbps
        .iter()
        .map(|rate| mbps(*rate))
        .collect::<Vec<_>>()
        .join(", ")
}

fn mbps(rate: u32) -> String {
    format!("{:.3}", f64::from(rate) / 1000.0)
        .trim_end_matches('0')
        .trim_end_matches('.')
        .into()
}

fn value(row: &Value, key: &str) -> String {
    match &row[key] {
        Value::String(value) => value.clone(),
        Value::Null => "—".into(),
        value => value.to_string(),
    }
}

fn age(at: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let minutes = now.saturating_sub(at) / 60;
    if minutes < 1 {
        return tr!("刚刚", "Just now").into();
    }
    if minutes < 60 {
        return format!("{minutes} {}", tr!("分钟前", "min ago"));
    }
    if minutes < 1440 {
        return format!("{} {}", minutes / 60, tr!("小时前", "h ago"));
    }
    format!("{} {}", minutes / 1440, tr!("天前", "d ago"))
}

fn status(raw: &str) -> &str {
    match raw {
        "owner" => tr!("所有者", "Owner"),
        "member" => tr!("普通成员", "Member"),
        "vip" => "VIP",
        "online" => tr!("在线", "Online"),
        "offline" => tr!("离线", "Offline"),
        "active" => tr!("活动", "Active"),
        "suspended" => tr!("已停用", "Suspended"),
        "expired" => tr!("已过期", "Expired"),
        "offering" => tr!("连接中", "Connecting"),
        "ready" => tr!("就绪", "Ready"),
        "direct" => tr!("直连", "Direct"),
        "relay" => tr!("中继", "Relay"),
        "host" => tr!("被控端", "Host"),
        "controller" => tr!("主控端", "Controller"),
        "queued" => tr!("已排队", "Queued"),
        "waiting_for_idle" => tr!("等待空闲", "Waiting for idle"),
        "downloading" => tr!("正在下载", "Downloading"),
        "cleaning" => tr!("正在清理", "Cleaning"),
        "failed" => tr!("失败", "Failed"),
        "completed" => tr!("已完成", "Completed"),
        "cancelled" => tr!("已取消", "Cancelled"),
        _ => raw,
    }
}
