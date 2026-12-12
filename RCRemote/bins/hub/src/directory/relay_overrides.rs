use super::{Directory, Node, NodeConfig, Store};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU16;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RelayPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ingress_mbps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    egress_mbps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capacity: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow_updates: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    priority: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    city: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    country: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    display: Option<DisplayPatch>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DisplayPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    name_zh: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name_en: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    city_en: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sequence: Option<NonZeroU16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    large_region: Option<String>,
}

#[derive(Debug)]
pub(crate) enum RelayPatchError {
    NotFound,
    Removing,
    Invalid(&'static str),
    Database(rusqlite::Error),
}

impl Directory {
    pub(crate) fn patch_relay(
        &mut self,
        id: &str,
        patch: RelayPatch,
        actor: &str,
    ) -> Result<(), RelayPatchError> {
        if self.relay_removal_pending(id) {
            return Err(RelayPatchError::Removing);
        }
        let node = self
            .nodes
            .iter_mut()
            .find(|node| node.config.public.id == id)
            .ok_or(RelayPatchError::NotFound)?;
        if patch.is_empty() {
            return Err(RelayPatchError::Invalid("请选择需要修改的中继配置"));
        }
        let config = patch
            .apply_to(&node.config)
            .map_err(RelayPatchError::Invalid)?;
        self.store
            .save_relay_override(id, &patch, actor)
            .map_err(RelayPatchError::Database)?;
        node.config = config;
        Ok(())
    }

    /// Call during Hub startup before starting health checks or serving requests.
    pub(crate) fn load_relay_overrides(&mut self) -> Result<(), String> {
        Self::restore_node_overrides(&self.store, &mut self.nodes)
    }

    pub(crate) fn restore_node_overrides(store: &Store, nodes: &mut [Node]) -> Result<(), String> {
        let mut overrides = Vec::new();
        // Iterate configured nodes only. A saved override cannot add a relay.
        for (index, node) in nodes.iter().enumerate() {
            let id = &node.config.public.id;
            if let Some(patch) = store
                .relay_override(id)
                .map_err(|error| format!("无法读取中继配置覆盖 / {id}: {error}"))?
            {
                let config = patch
                    .apply_to(&node.config)
                    .map_err(|error| format!("中继配置覆盖无效 / {id}: {error}"))?;
                overrides.push((index, config));
            }
        }
        for (index, config) in overrides {
            nodes[index].config = config;
        }
        Ok(())
    }
}

impl RelayPatch {
    fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.ingress_mbps.is_none()
            && self.egress_mbps.is_none()
            && self.capacity.is_none()
            && self.allow_updates.is_none()
            && self.priority.is_none()
            && self.city.is_none()
            && self.country.is_none()
            && self.region.is_none()
            && self.display.as_ref().is_none_or(DisplayPatch::is_empty)
    }

    fn apply_to(&self, current: &NodeConfig) -> Result<NodeConfig, &'static str> {
        self.validate()?;
        let mut config = current.clone();
        config.enabled = self.enabled.unwrap_or(config.enabled);
        config.ingress_mbps = self.ingress_mbps.unwrap_or(config.ingress_mbps);
        config.egress_mbps = self.egress_mbps.unwrap_or(config.egress_mbps);
        config.capacity = self.capacity.unwrap_or(config.capacity);
        config.allow_updates = self.allow_updates.unwrap_or(config.allow_updates);
        config.priority = self.priority.unwrap_or(config.priority);
        let relay = &mut config.public;
        if let Some(city) = &self.city {
            relay.city = city.trim().into();
        }
        if let Some(country) = &self.country {
            relay.country.clone_from(country);
        }
        if let Some(region) = &self.region {
            relay.region = region.trim().into();
        }
        if let Some(display) = &self.display {
            for (dest, source) in [
                (&mut relay.display.name_zh, &display.name_zh),
                (&mut relay.display.name_en, &display.name_en),
                (&mut relay.display.city_en, &display.city_en),
                (&mut relay.display.large_region, &display.large_region),
            ] {
                if let Some(value) = source {
                    *dest = value.trim().into();
                }
            }
            relay.display.sequence = display.sequence.or(relay.display.sequence);
        }
        Ok(config)
    }

    fn validate(&self) -> Result<(), &'static str> {
        if self
            .capacity
            .is_some_and(|value| !(1..=100_000).contains(&value))
        {
            return Err("中继容量须为 1–100000");
        }
        if [self.ingress_mbps, self.egress_mbps]
            .into_iter()
            .flatten()
            .any(|value| !(1..=100_000).contains(&value))
        {
            return Err("中继带宽须为 1–100000 Mbps");
        }
        for (value, limit) in [(&self.city, 64), (&self.region, 32)] {
            if value.as_ref().is_some_and(|value| {
                value.trim().is_empty()
                    || value.len() > limit
                    || value.chars().any(char::is_control)
            }) {
                return Err("中继城市或地区无效");
            }
        }
        if self.country.as_ref().is_some_and(|value| {
            value.len() != 2 || !value.bytes().all(|byte| byte.is_ascii_uppercase())
        }) {
            return Err("国家或地区须使用两个大写字母");
        }
        if let Some(display) = &self.display {
            display.validate()?;
        }
        Ok(())
    }
}

impl DisplayPatch {
    fn is_empty(&self) -> bool {
        self.name_zh.is_none()
            && self.name_en.is_none()
            && self.city_en.is_none()
            && self.sequence.is_none()
            && self.large_region.is_none()
    }

    fn validate(&self) -> Result<(), &'static str> {
        if [&self.name_zh, &self.name_en, &self.city_en]
            .into_iter()
            .flatten()
            .any(|label| label.chars().count() > 64 || label.chars().any(char::is_control))
        {
            return Err("中继展示名称须在 64 个字符以内");
        }
        if self.large_region.as_ref().is_some_and(|value| {
            let value = value.trim();
            value.len() > 32
                || (!value.is_empty()
                    && value.split('-').any(|part| {
                        part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_alphanumeric())
                    }))
        }) {
            return Err("中继大区代码须使用字母、数字或连字符");
        }
        Ok(())
    }
}
