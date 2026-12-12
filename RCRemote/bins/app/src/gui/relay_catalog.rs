use crate::hub::{RelayLatency, RelayStatus};
use rcremote::hub::RelayNode;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) struct RelayRegion<'a> {
    pub heading: String,
    pub countries: Vec<RelayCountry<'a>>,
}

pub(crate) struct RelayCountry<'a> {
    pub heading: String,
    pub nodes: Vec<RelayEntry<'a>>,
}

pub(crate) struct RelayEntry<'a> {
    pub name: String,
    pub status: &'a RelayStatus,
}

struct Location<'a> {
    status: &'a RelayStatus,
    country: String,
    large_region: String,
}

/// Presentation order only. The Hub still selects the automatic route.
pub(crate) fn groups<'a>(
    nodes: &'a [RelayStatus],
    device_region: &str,
    chinese: bool,
) -> Vec<RelayRegion<'a>> {
    let locations: Vec<_> = nodes
        .iter()
        .map(|status| {
            let country = country_code(&status.node.country);
            Location {
                status,
                large_region: large_region(&status.node, &country),
                country,
            }
        })
        .collect();
    let device_region = device_region.trim().to_ascii_uppercase();
    let in_device_region = |location: &Location<'_>| {
        !device_region.is_empty()
            && location
                .status
                .node
                .region
                .trim()
                .eq_ignore_ascii_case(&device_region)
    };
    let nearby: Vec<_> = locations
        .iter()
        .filter(|location| in_device_region(location))
        .collect();
    let is_known_country = |code: &str| {
        !code.is_empty()
            && (region_for_country(code).is_some()
                || locations.iter().any(|location| location.country == code))
    };
    let device_country = if is_known_country(&device_region) {
        device_region.as_str()
    } else if let Some(first) = nearby.first().filter(|first| {
        !first.country.is_empty()
            && nearby
                .iter()
                .all(|location| location.country == first.country)
    }) {
        &first.country
    } else {
        device_region
            .split_once('-')
            .map(|(prefix, _)| prefix)
            .filter(|prefix| is_known_country(prefix))
            .unwrap_or_default()
    };
    let device_area = if !device_region.is_empty()
        && (region_info(&device_region).is_some()
            || locations
                .iter()
                .any(|location| location.large_region == device_region))
    {
        device_region.as_str()
    } else if let Some(first) = nearby.first().filter(|first| {
        !first.large_region.is_empty()
            && nearby
                .iter()
                .all(|location| location.large_region == first.large_region)
    }) {
        &first.large_region
    } else {
        region_for_country(device_country).map_or("", |region| region.code)
    };

    let sequences = city_sequences(nodes);
    let mut by_country = BTreeMap::new();
    for location in &locations {
        let proximity = if in_device_region(location) {
            0
        } else if !device_country.is_empty() && location.country == device_country {
            1
        } else if !device_area.is_empty() && location.large_region == device_area {
            2
        } else {
            3
        };
        let status = location.status;
        let rtt = match status.latency {
            RelayLatency::Measured(ms) => u64::from(ms),
            RelayLatency::Unmeasured | RelayLatency::Unavailable => u64::MAX,
        };
        let id = status.node.id.as_str();
        let sequence = sequences[id];
        let row = RelayEntry {
            name: name_with_sequence(&status.node, chinese, sequence),
            status,
        };
        by_country
            .entry((location.large_region.as_str(), location.country.as_str()))
            .or_insert_with(Vec::new)
            .push(((proximity, rtt), sequence, id, row));
    }

    let mut by_region = BTreeMap::new();
    for ((region, country), mut rows) in by_country {
        rows.sort_by_key(|row| (row.0, row.1, row.2));
        let priority = rows[0].0;
        let group = RelayCountry {
            heading: country_heading(country, chinese).into(),
            nodes: rows.into_iter().map(|(_, _, _, entry)| entry).collect(),
        };
        let order = (priority, country.is_empty(), country);
        by_region
            .entry(region)
            .or_insert_with(Vec::new)
            .push((order, group));
    }

    let mut regions: Vec<_> = by_region
        .into_iter()
        .map(|(region, mut countries)| {
            countries.sort_by_key(|(order, _)| *order);
            let ((priority, _, _), _) = &countries[0];
            let order = (*priority, region.is_empty(), region);
            let group = RelayRegion {
                heading: region_heading(region, chinese).into(),
                countries: countries.into_iter().map(|(_, group)| group).collect(),
            };
            (order, group)
        })
        .collect();
    regions.sort_by_key(|(order, _)| *order);
    regions.into_iter().map(|(_, group)| group).collect()
}

pub(crate) fn public_name(node: &RelayNode, chinese: bool) -> String {
    name_with_sequence(node, chinese, sequence_hint(node).unwrap_or(1))
}

pub(crate) fn name_for_id(nodes: &[RelayStatus], node_id: &str, chinese: bool) -> Option<String> {
    let status = nodes.iter().find(|status| status.node.id == node_id)?;
    Some(name_with_sequence(
        &status.node,
        chinese,
        city_sequences(nodes)[node_id],
    ))
}

fn name_with_sequence(node: &RelayNode, chinese: bool, sequence: u32) -> String {
    let display = &node.display;
    let name = translated(chinese, &display.name_zh, &display.name_en).trim();
    if !name.is_empty() {
        return name.into();
    }

    let (city_zh, city_en) = city_names(node);
    let city = translated(chinese, city_zh, city_en);
    let country = country_code(&node.country);
    let region = large_region(node, &country);
    let place = if !city.is_empty() {
        city
    } else if !country.is_empty() {
        country_heading(&country, chinese)
    } else if !region.is_empty() {
        region_heading(&region, chinese)
    } else if !node.region.trim().is_empty() {
        node.region.trim()
    } else {
        let fallback = translated(chinese, &display.name_en, &display.name_zh).trim();
        return if fallback.is_empty() {
            node.id.clone()
        } else {
            fallback.into()
        };
    };
    let separator = if chinese && !place.is_ascii() {
        ""
    } else {
        " "
    };
    format!("{place}{separator}{sequence}")
}

fn sequence_hint(node: &RelayNode) -> Option<u32> {
    node.display
        .sequence
        .or_else(|| node.id.rsplit_once('-')?.1.parse().ok())
        .map(|sequence| u32::from(sequence.get()))
}

fn city_sequences(nodes: &[RelayStatus]) -> BTreeMap<&str, u32> {
    let mut places = BTreeMap::new();
    for status in nodes {
        let node = &status.node;
        let (city, _) = city_names(node);
        let country = country_code(&node.country);
        let place = if city.is_empty() && country.is_empty() {
            let region = large_region(node, &country);
            if region.is_empty() {
                node.region.trim().to_ascii_uppercase()
            } else {
                region
            }
        } else {
            city.to_lowercase()
        };
        places
            .entry((country, place))
            .or_insert_with(Vec::new)
            .push(node);
    }

    let mut assigned = BTreeMap::new();
    for mut nodes in places.into_values() {
        nodes.sort_by_key(|node| (node.display.sequence.is_none(), node.id.as_str()));
        let mut used = BTreeSet::new();
        for node in &nodes {
            if let Some(sequence) = sequence_hint(node).filter(|sequence| used.insert(*sequence)) {
                assigned.insert(node.id.as_str(), sequence);
            }
        }
        let mut next = 1;
        for node in nodes {
            assigned.entry(node.id.as_str()).or_insert_with(|| {
                while !used.insert(next) {
                    next += 1;
                }
                next
            });
        }
    }
    assigned
}

fn city_names(node: &RelayNode) -> (&str, &str) {
    let city = node.city.trim();
    let city_en = node.display.city_en.trim();
    let known = CITIES.iter().find(|(zh, en, aliases)| {
        city == *zh
            || city.eq_ignore_ascii_case(en)
            || aliases.iter().any(|alias| city.eq_ignore_ascii_case(alias))
            || (!city_en.is_empty() && city_en.eq_ignore_ascii_case(en))
    });
    let chinese = known.map_or(
        if city.is_empty() { city_en } else { city },
        |(zh, _, _)| zh,
    );
    let english = if city_en.is_empty() {
        known.map_or(city, |(_, en, _)| en)
    } else {
        city_en
    };
    (chinese, english)
}

fn translated<'a>(chinese: bool, zh: &'a str, en: &'a str) -> &'a str {
    if chinese {
        zh
    } else {
        en
    }
}

fn country_code(country: &str) -> String {
    let code = country.trim();
    if code.len() == 2 && code.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        code.to_ascii_uppercase()
    } else {
        String::new()
    }
}

fn large_region(node: &RelayNode, country: &str) -> String {
    let configured = node.display.large_region.trim();
    if configured.is_empty() {
        region_for_country(country).map_or_else(String::new, |region| region.code.into())
    } else {
        configured.to_ascii_uppercase()
    }
}

fn region_for_country(code: &str) -> Option<&'static Region> {
    REGIONS
        .iter()
        .find(|region| region.countries.iter().any(|(iso, _, _)| *iso == code))
}

fn region_info(code: &str) -> Option<&'static Region> {
    REGIONS.iter().find(|region| region.code == code)
}

fn region_heading(code: &str, chinese: bool) -> &str {
    match code {
        "" => translated(chinese, "其他地区", "Other regions"),
        "APAC" => translated(chinese, "亚太", "Asia Pacific"),
        "ASIA" => translated(chinese, "亚洲", "Asia"),
        _ => region_info(code).map_or(code, |region| translated(chinese, region.zh, region.en)),
    }
}

fn country_heading(code: &str, chinese: bool) -> &str {
    if code.is_empty() {
        return translated(
            chinese,
            "未设置国家或地区",
            "Country or territory unspecified",
        );
    }
    REGIONS
        .iter()
        .flat_map(|region| region.countries)
        .find(|(iso, _, _)| *iso == code)
        .map_or(code, |&(_, zh, en)| translated(chinese, zh, en))
}

struct Region {
    code: &'static str,
    zh: &'static str,
    en: &'static str,
    countries: &'static [(&'static str, &'static str, &'static str)],
}

const REGIONS: &[Region] = &[
    Region {
        code: "EAST-ASIA",
        zh: "东亚",
        en: "East Asia",
        countries: &[
            ("CN", "中国", "China"),
            ("HK", "香港", "Hong Kong"),
            ("JP", "日本", "Japan"),
            ("KR", "韩国", "South Korea"),
            ("KP", "朝鲜", "North Korea"),
            ("MO", "澳门", "Macao"),
            ("MN", "蒙古", "Mongolia"),
            ("TW", "台湾", "Taiwan"),
        ],
    },
    Region {
        code: "SOUTHEAST-ASIA",
        zh: "东南亚",
        en: "Southeast Asia",
        countries: &[
            ("BN", "文莱", "Brunei"),
            ("ID", "印度尼西亚", "Indonesia"),
            ("KH", "柬埔寨", "Cambodia"),
            ("LA", "老挝", "Laos"),
            ("MM", "缅甸", "Myanmar"),
            ("MY", "马来西亚", "Malaysia"),
            ("PH", "菲律宾", "Philippines"),
            ("SG", "新加坡", "Singapore"),
            ("TH", "泰国", "Thailand"),
            ("TL", "东帝汶", "Timor-Leste"),
            ("VN", "越南", "Vietnam"),
        ],
    },
    Region {
        code: "SOUTH-ASIA",
        zh: "南亚",
        en: "South Asia",
        countries: &[
            ("AF", "阿富汗", "Afghanistan"),
            ("BD", "孟加拉国", "Bangladesh"),
            ("BT", "不丹", "Bhutan"),
            ("IN", "印度", "India"),
            ("LK", "斯里兰卡", "Sri Lanka"),
            ("MV", "马尔代夫", "Maldives"),
            ("NP", "尼泊尔", "Nepal"),
            ("PK", "巴基斯坦", "Pakistan"),
        ],
    },
    Region {
        code: "CENTRAL-ASIA",
        zh: "中亚",
        en: "Central Asia",
        countries: &[
            ("KZ", "哈萨克斯坦", "Kazakhstan"),
            ("KG", "吉尔吉斯斯坦", "Kyrgyzstan"),
            ("TJ", "塔吉克斯坦", "Tajikistan"),
            ("TM", "土库曼斯坦", "Turkmenistan"),
            ("UZ", "乌兹别克斯坦", "Uzbekistan"),
        ],
    },
    Region {
        code: "WEST-ASIA",
        zh: "西亚",
        en: "West Asia",
        countries: &[
            ("AE", "阿联酋", "United Arab Emirates"),
            ("BH", "巴林", "Bahrain"),
            ("IL", "以色列", "Israel"),
            ("IQ", "伊拉克", "Iraq"),
            ("IR", "伊朗", "Iran"),
            ("JO", "约旦", "Jordan"),
            ("KW", "科威特", "Kuwait"),
            ("LB", "黎巴嫩", "Lebanon"),
            ("OM", "阿曼", "Oman"),
            ("QA", "卡塔尔", "Qatar"),
            ("SA", "沙特阿拉伯", "Saudi Arabia"),
            ("TR", "土耳其", "Türkiye"),
        ],
    },
    Region {
        code: "EUROPE",
        zh: "欧洲",
        en: "Europe",
        countries: &[
            ("AT", "奥地利", "Austria"),
            ("BE", "比利时", "Belgium"),
            ("CH", "瑞士", "Switzerland"),
            ("CZ", "捷克", "Czechia"),
            ("DE", "德国", "Germany"),
            ("DK", "丹麦", "Denmark"),
            ("ES", "西班牙", "Spain"),
            ("FI", "芬兰", "Finland"),
            ("FR", "法国", "France"),
            ("GB", "英国", "United Kingdom"),
            ("GR", "希腊", "Greece"),
            ("IE", "爱尔兰", "Ireland"),
            ("IT", "意大利", "Italy"),
            ("NL", "荷兰", "Netherlands"),
            ("NO", "挪威", "Norway"),
            ("PL", "波兰", "Poland"),
            ("PT", "葡萄牙", "Portugal"),
            ("RO", "罗马尼亚", "Romania"),
            ("RU", "俄罗斯", "Russia"),
            ("SE", "瑞典", "Sweden"),
            ("UA", "乌克兰", "Ukraine"),
        ],
    },
    Region {
        code: "NORTH-AMERICA",
        zh: "北美",
        en: "North America",
        countries: &[("CA", "加拿大", "Canada"), ("US", "美国", "United States")],
    },
    Region {
        code: "LATIN-AMERICA",
        zh: "拉丁美洲",
        en: "Latin America",
        countries: &[
            ("AR", "阿根廷", "Argentina"),
            ("BR", "巴西", "Brazil"),
            ("CL", "智利", "Chile"),
            ("CO", "哥伦比亚", "Colombia"),
            ("MX", "墨西哥", "Mexico"),
            ("PE", "秘鲁", "Peru"),
        ],
    },
    Region {
        code: "AFRICA",
        zh: "非洲",
        en: "Africa",
        countries: &[
            ("DZ", "阿尔及利亚", "Algeria"),
            ("EG", "埃及", "Egypt"),
            ("ET", "埃塞俄比亚", "Ethiopia"),
            ("GH", "加纳", "Ghana"),
            ("KE", "肯尼亚", "Kenya"),
            ("MA", "摩洛哥", "Morocco"),
            ("NG", "尼日利亚", "Nigeria"),
            ("ZA", "南非", "South Africa"),
        ],
    },
    Region {
        code: "OCEANIA",
        zh: "大洋洲",
        en: "Oceania",
        countries: &[
            ("AU", "澳大利亚", "Australia"),
            ("NZ", "新西兰", "New Zealand"),
            ("FJ", "斐济", "Fiji"),
        ],
    },
];

type City = (&'static str, &'static str, &'static [&'static str]);

const CITIES: &[City] = &[
    ("上海", "Shanghai", &[]),
    ("北京", "Beijing", &[]),
    ("广州", "Guangzhou", &["廣州"]),
    ("深圳", "Shenzhen", &[]),
    ("杭州", "Hangzhou", &[]),
    ("宁波", "Ningbo", &["寧波"]),
    ("南京", "Nanjing", &[]),
    ("苏州", "Suzhou", &["蘇州"]),
    ("香港", "Hong Kong", &[]),
    ("台北", "Taipei", &["臺北"]),
    ("首尔", "Seoul", &["首爾", "서울", "汉城", "漢城"]),
    ("东京", "Tokyo", &["東京"]),
    ("大阪", "Osaka", &[]),
    ("新加坡", "Singapore", &[]),
    ("法兰克福", "Frankfurt", &["Frankfurt am Main"]),
    ("伦敦", "London", &[]),
    ("洛杉矶", "Los Angeles", &[]),
    ("悉尼", "Sydney", &[]),
];

#[cfg(test)]
mod tests {
    use super::*;
    use rcremote::hub::RelayLoad;

    fn relay(id: &str, country: &str, region: &str, city: &str, rtt: Option<u32>) -> RelayStatus {
        RelayStatus {
            node: RelayNode {
                id: id.into(),
                address: String::new(),
                region: region.into(),
                country: country.into(),
                city: city.into(),
                display: Default::default(),
            },
            load: RelayLoad {
                percent: 0,
                online: true,
                accepting: true,
            },
            latency: rtt.map_or(RelayLatency::Unmeasured, RelayLatency::Measured),
            measured_at: None,
        }
    }

    #[test]
    fn names_use_location_when_legacy_nodes_have_no_display_metadata() {
        let shanghai = relay("aliyun-1", "CN", "CN-EAST", "上海", Some(13));
        assert_eq!(public_name(&shanghai.node, true), "上海1");
        assert_eq!(public_name(&shanghai.node, false), "Shanghai 1");

        let mut seoul = relay("aws-seoul-1", "KR", "KR-SEOUL", "서울", None).node;
        assert_eq!(public_name(&seoul, true), "首尔1");
        assert_eq!(public_name(&seoul, false), "Seoul 1");
        seoul.display.name_zh = "首尔专线".into();
        seoul.display.city_en = "Seoul Metro".into();
        seoul.display.sequence = std::num::NonZeroU16::new(3);
        assert_eq!(public_name(&seoul, true), "首尔专线");
        assert_eq!(public_name(&seoul, false), "Seoul Metro 3");
        seoul.display.name_en = "Seoul Private Link".into();
        assert_eq!(public_name(&seoul, false), "Seoul Private Link");

        let country_only = relay("hidden", "SG", "", "", None);
        assert_eq!(public_name(&country_only.node, true), "新加坡1");
        let unlocated = relay("unlocated-1", "", "", "", None);
        assert_eq!(public_name(&unlocated.node, true), "unlocated-1");
    }

    #[test]
    fn duplicate_numbers_are_resolved_by_place_and_stable_id() {
        let mut explicit = relay("private", "CN", "CN-EAST", "Shanghai", Some(1));
        explicit.node.display.sequence = std::num::NonZeroU16::new(1);
        let mut nodes = vec![
            relay("vendor-1", "CN", "CN-EAST", "上海", Some(2)),
            relay("legacy", "CN", "CN-EAST", "上海", Some(3)),
            relay("another", "KR", "KR-SEOUL", "Seoul", Some(4)),
            explicit,
        ];
        let expected = [
            ("private", "Shanghai 1"),
            ("vendor-1", "Shanghai 3"),
            ("legacy", "Shanghai 2"),
            ("another", "Seoul 1"),
        ];
        for (id, name) in expected {
            assert_eq!(name_for_id(&nodes, id, false).as_deref(), Some(name));
        }
        nodes.reverse();
        for group in groups(&nodes, "CN", false) {
            for entry in group
                .countries
                .into_iter()
                .flat_map(|country| country.nodes)
            {
                let (_, name) = expected
                    .iter()
                    .find(|(id, _)| *id == entry.status.node.id)
                    .unwrap();
                assert_eq!(entry.name.as_str(), *name);
            }
        }
        assert_eq!(name_for_id(&nodes, "missing", false), None);
    }

    #[test]
    fn configured_device_geography_precedes_rtt_and_language_does_not_affect_order() {
        let nodes = [
            relay("seoul", "KR", "KR-SEOUL", "Seoul", Some(5)),
            relay("frankfurt", "DE", "DE-HE", "Frankfurt", Some(2)),
            relay("shanghai", "CN", "CN-EAST", "Shanghai", None),
            relay("beijing", "CN", "CN-NORTH", "Beijing", Some(25)),
            relay("singapore", "SG", "SG", "Singapore", Some(13)),
        ];
        let nearby = groups(&nodes, " cn-east ", true);
        assert_eq!(
            nearby
                .iter()
                .map(|group| group.heading.as_str())
                .collect::<Vec<_>>(),
            ["东亚", "欧洲", "东南亚"]
        );
        let countries = &nearby[0].countries;
        assert_eq!(countries[0].heading, "中国");
        assert_eq!(countries[0].nodes[0].status.node.id, "shanghai");
        assert_eq!(countries[0].nodes[1].status.node.id, "beijing");
        assert_eq!(countries[1].heading, "韩国");
        assert_eq!(
            groups(&nodes, "CN", false)[0].countries[0].nodes[0]
                .status
                .node
                .id,
            "beijing"
        );
        for chinese in [true, false] {
            let by_rtt = groups(&nodes, "", chinese);
            assert_eq!(by_rtt[0].countries[0].nodes[0].status.node.id, "frankfurt");
            assert_eq!(by_rtt[1].countries[0].nodes[0].status.node.id, "seoul");
        }
    }

    #[test]
    fn explicit_large_region_and_missing_rtt_have_stable_grouping() {
        let mut shanghai = relay("shanghai", "CN", "HQ", "上海", None);
        shanghai.node.display.large_region = "apac".into();
        let mut singapore = relay("singapore", "SG", "SG", "Singapore", None);
        singapore.node.display.large_region = "APAC".into();
        singapore.latency = RelayLatency::Unavailable;
        let seoul = relay("seoul", "KR", "KR-SEOUL", "首尔", None);
        let unknown_country = relay("other", "AQ", "ANTARCTIC", "McMurdo Station", None);
        let nodes = [unknown_country, singapore, seoul, shanghai];
        let grouped = groups(&nodes, "HQ", false);
        assert_eq!(
            grouped
                .iter()
                .map(|group| group.heading.as_str())
                .collect::<Vec<_>>(),
            ["Asia Pacific", "East Asia", "Other regions"]
        );
        assert_eq!(
            grouped[0]
                .countries
                .iter()
                .map(|group| group.heading.as_str())
                .collect::<Vec<_>>(),
            ["China", "Singapore"]
        );
        assert_eq!(grouped[2].countries[0].heading, "AQ");
    }
}
