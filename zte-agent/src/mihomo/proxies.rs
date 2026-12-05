use serde_json::{json, Map, Value};

/// Build the compact proxy-group payload used by the Web UI. Only groups with
/// an `all` list (selectors, url-test, fallback, etc.) are included; plain
/// proxies have no `all` field. Manual switching is offered only for groups
/// whose type is `Selector`; other group types are displayed read-only.
/// Also collects the most recent non-zero delay measurement (ms) for each
/// proxy/group from Mihomo's `history` array.
pub fn build_proxy_groups(value: &Value) -> Value {
    let mut groups = Vec::new();
    let mut delays = Map::new();
    if let Some(proxies) = value["proxies"].as_object() {
        for (name, info) in proxies {
            if let Some(delay) = latest_delay(info) {
                delays.insert(name.clone(), json!(delay));
            }
            let Some(all) = info["all"].as_array() else {
                continue;
            };
            let all: Vec<String> = all
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            if all.is_empty() {
                continue;
            }
            let kind = info["type"].as_str().unwrap_or("").to_string();
            let selectable = kind.eq_ignore_ascii_case("selector");
            groups.push(json!({
                "name": name,
                "type": kind,
                "now": info["now"],
                "all": all,
                "selectable": selectable,
            }));
        }
    }
    groups.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or("")
            .cmp(b["name"].as_str().unwrap_or(""))
    });
    json!({"groups": groups, "count": groups.len(), "delays": Value::Object(delays)})
}

fn latest_delay(info: &Value) -> Option<u64> {
    let hist = info["history"].as_array()?;
    let last = hist.last()?;
    let delay = last["delay"].as_u64()?;
    (delay > 0).then_some(delay)
}

/// Compact snapshot of Mihomo active connections for the Web UI.
/// Sorts newest-first and caps the list to keep mobile browser payloads snappy.
pub fn build_connections(value: &Value, max_items: usize) -> Value {
    let raw = value["connections"]
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or(&[]);
    let total_count = raw.len();
    let mut items: Vec<Value> = raw
        .iter()
        .map(|c| {
            let meta = &c["metadata"];
            let host = meta["host"].as_str().unwrap_or("");
            let dst_ip = meta["destinationIP"].as_str().unwrap_or("");
            let dst_port = meta["destinationPort"].as_str().unwrap_or("");
            let target = if !host.is_empty() {
                if dst_port.is_empty() {
                    host.to_string()
                } else {
                    format!("{host}:{dst_port}")
                }
            } else if !dst_ip.is_empty() {
                if dst_port.is_empty() {
                    dst_ip.to_string()
                } else {
                    format!("{dst_ip}:{dst_port}")
                }
            } else {
                String::new()
            };
            let chains: Vec<String> = c["chains"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            json!({
                "id": c["id"].as_str().unwrap_or(""),
                "target": target,
                "host": host,
                "destination_ip": dst_ip,
                "destination_port": dst_port,
                "source_ip": meta["sourceIP"].as_str().unwrap_or(""),
                "network": meta["network"].as_str().unwrap_or(""),
                "conn_type": meta["type"].as_str().unwrap_or(""),
                "rule": c["rule"].as_str().unwrap_or(""),
                "rule_payload": c["rulePayload"].as_str().unwrap_or(""),
                "chains": chains,
                "upload": c["upload"].as_u64().unwrap_or(0),
                "download": c["download"].as_u64().unwrap_or(0),
                "start": c["start"].as_str().unwrap_or(""),
            })
        })
        .collect();
    // Newest first (RFC3339 timestamps sort lexicographically).
    items.sort_by(|a, b| {
        b["start"]
            .as_str()
            .unwrap_or("")
            .cmp(a["start"].as_str().unwrap_or(""))
    });
    if items.len() > max_items {
        items.truncate(max_items);
    }
    json!({
        "download_total": value["downloadTotal"].as_u64().unwrap_or(0),
        "upload_total": value["uploadTotal"].as_u64().unwrap_or(0),
        "memory": value["memory"].as_u64().unwrap_or(0),
        "total_count": total_count,
        "connections": items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_groups_with_an_all_list_and_marks_selectors() {
        let value = json!({
            "proxies": {
                "PROXY": {
                    "type": "Selector",
                    "now": "node-a",
                    "all": ["node-a", "node-b"]
                },
                "AUTO": {
                    "type": "URLTest",
                    "now": "node-b",
                    "all": ["node-a", "node-b"]
                },
                "node-a": {
                    "type": "Shadowsocks",
                    "history": [{"time": "2026-12-05T00:00:00Z", "delay": 142}]
                },
                "node-b": {
                    "type": "Shadowsocks",
                    "history": [{"time": "2026-12-05T00:00:00Z", "delay": 0}]
                },
                "EMPTY": {
                    "type": "Selector",
                    "now": null,
                    "all": []
                }
            }
        });
        let out = build_proxy_groups(&value);
        assert_eq!(out["count"].as_u64(), Some(2));
        let groups = out["groups"].as_array().unwrap();
        assert_eq!(groups[0]["name"].as_str(), Some("AUTO"));
        assert_eq!(groups[0]["selectable"].as_bool(), Some(false));
        assert_eq!(groups[1]["name"].as_str(), Some("PROXY"));
        assert_eq!(groups[1]["selectable"].as_bool(), Some(true));
        assert_eq!(groups[1]["now"].as_str(), Some("node-a"));
        assert_eq!(out["delays"]["node-a"].as_u64(), Some(142));
        assert!(out["delays"].get("node-b").is_none());
    }

    #[test]
    fn builds_compact_connections_newest_first() {
        let value = json!({
            "downloadTotal": 1000,
            "uploadTotal": 200,
            "memory": 4096,
            "connections": [
                {
                    "id": "older",
                    "upload": 10,
                    "download": 20,
                    "start": "2026-12-05T10:00:00Z",
                    "chains": ["node-a", "PROXY"],
                    "rule": "RuleSet",
                    "rulePayload": "google",
                    "metadata": {
                        "network": "tcp",
                        "type": "TUN",
                        "sourceIP": "192.168.0.20",
                        "destinationIP": "142.250.1.1",
                        "destinationPort": "443",
                        "host": "www.google.com"
                    }
                },
                {
                    "id": "newer",
                    "upload": 5,
                    "download": 50,
                    "start": "2026-12-05T10:01:00Z",
                    "chains": ["DIRECT"],
                    "rule": "Match",
                    "rulePayload": "",
                    "metadata": {
                        "network": "udp",
                        "type": "TUN",
                        "sourceIP": "192.168.0.21",
                        "destinationIP": "1.1.1.1",
                        "destinationPort": "53",
                        "host": ""
                    }
                }
            ]
        });
        let out = build_connections(&value, 10);
        assert_eq!(out["total_count"].as_u64(), Some(2));
        let conns = out["connections"].as_array().unwrap();
        assert_eq!(conns[0]["id"].as_str(), Some("newer"));
        assert_eq!(conns[0]["target"].as_str(), Some("1.1.1.1:53"));
        assert_eq!(conns[1]["id"].as_str(), Some("older"));
        assert_eq!(conns[1]["target"].as_str(), Some("www.google.com:443"));
    }

    #[test]
    fn handles_missing_or_malformed_proxies() {
        assert_eq!(build_proxy_groups(&json!({}))["count"].as_u64(), Some(0));
        assert_eq!(
            build_proxy_groups(&json!({"proxies": []}))["count"].as_u64(),
            Some(0)
        );
    }
}
