use crate::openai::{ChatMessage, ToolDefinition};
use crate::provider::ProviderUsage;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SessionKey {
    model: String,
    effort: String,
    schema_sig: [u8; 32],
    messages_hash: [u8; 32],
}

#[derive(Debug, Clone)]
struct CachedEntry {
    conversation_id: String,
    cumulative_usage: ProviderUsage,
    last_used: Instant,
    body_hash: Option<[u8; 32]>,
}

#[derive(Debug, Clone)]
pub struct SessionHit {
    pub conversation_id: String,
    pub split_index: usize,
    pub prev_usage: ProviderUsage,
    pub system_prompt_updated: Option<String>,
    pub match_kind: &'static str,
}

#[derive(Debug, Clone)]
pub enum SessionLookup {
    Hit(SessionHit),
    Miss(&'static str),
}

pub struct SessionCache {
    max_entries: usize,
    ttl: Duration,
    entries: Mutex<HashMap<SessionKey, CachedEntry>>,
}

impl SessionCache {
    pub fn new(max_entries: usize, ttl: Duration) -> Self {
        Self {
            max_entries,
            ttl,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Computes a deterministic SHA-256 signature for the active tool set and response schema.
    pub fn hash_schema_context(
        tools: Option<&[ToolDefinition]>,
        json_schema: Option<&Value>,
    ) -> [u8; 32] {
        let mut hasher = Sha256::new();
        if let Some(defs) = tools {
            hasher.update(b"tools:");
            let canonical: Vec<Value> = defs
                .iter()
                .filter_map(|d| serde_json::to_value(d).ok())
                .collect();
            if let Ok(bytes) = serde_json::to_vec(&canonical) {
                hasher.update((bytes.len() as u64).to_le_bytes());
                hasher.update(&bytes);
            }
        } else {
            hasher.update(b"tools:none");
        }
        if let Some(schema) = json_schema {
            hasher.update(b"|schema:");
            if let Ok(bytes) = serde_json::to_vec(schema) {
                hasher.update((bytes.len() as u64).to_le_bytes());
                hasher.update(&bytes);
            }
        } else {
            hasher.update(b"|schema:none");
        }
        hasher.finalize().into()
    }

    /// Finds and claims (removes) the longest cached prefix `messages[0..split]`
    /// (with `1 <= split < messages.len()`) matching `(model, effort, schema_sig)`.
    ///
    /// When `allow_system_prompt_drift` is true and no exact prefix hit is found,
    /// attempts to match the post-system conversation body (requiring at least one
    /// matched non-system message) so dynamic timestamps/memory in leading system
    /// messages do not bust `agy`'s live KV prompt cache.
    ///
    /// Claiming on hit guarantees that an aborted or concurrent turn can never reuse
    /// or corrupt a conversation whose remote state may already have diverged.
    pub fn take_longest_prefix(
        &self,
        model: Option<&str>,
        effort: Option<&str>,
        schema_sig: &[u8; 32],
        messages: &[ChatMessage],
        allow_system_prompt_drift: bool,
    ) -> SessionLookup {
        if self.max_entries == 0 || self.ttl.is_zero() {
            return SessionLookup::Miss("cache_disabled");
        }
        if messages.len() < 2 {
            return SessionLookup::Miss("new_conversation");
        }

        let norm_model = normalize_opt(model);
        let norm_effort = normalize_opt(effort);
        let prefix_hashes = compute_prefix_hashes(messages);

        let now = Instant::now();
        let mut map = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        prune_expired(&mut map, now, self.ttl);

        for split in (1..messages.len()).rev() {
            let key = SessionKey {
                model: norm_model.clone(),
                effort: norm_effort.clone(),
                schema_sig: *schema_sig,
                messages_hash: prefix_hashes[split - 1],
            };
            if let Some(entry) = map.remove(&key) {
                return SessionLookup::Hit(SessionHit {
                    conversation_id: entry.conversation_id,
                    split_index: split,
                    prev_usage: entry.cumulative_usage,
                    system_prompt_updated: None,
                    match_kind: "exact",
                });
            }
        }

        if allow_system_prompt_drift {
            let sys_count = leading_system_count(messages);
            if sys_count > 0 && messages.len() > sys_count + 1 {
                let body_hashes = compute_prefix_hashes(&messages[sys_count..]);
                for split in (sys_count + 1..messages.len()).rev() {
                    let target_body_hash = body_hashes[split - sys_count - 1];
                    let best_key = map
                        .iter()
                        .filter(|(k, v)| {
                            k.model == norm_model
                                && k.effort == norm_effort
                                && k.schema_sig == *schema_sig
                                && v.body_hash == Some(target_body_hash)
                        })
                        .max_by_key(|(_, v)| v.last_used)
                        .map(|(k, _)| k.clone());

                    if let Some(key) = best_key {
                        if let Some(entry) = map.remove(&key) {
                            let updated_sys = join_leading_system_text(&messages[..sys_count]);
                            return SessionLookup::Hit(SessionHit {
                                conversation_id: entry.conversation_id,
                                split_index: split,
                                prev_usage: entry.cumulative_usage,
                                system_prompt_updated: if updated_sys.is_empty() {
                                    None
                                } else {
                                    Some(updated_sys)
                                },
                                match_kind: "system_drift",
                            });
                        }
                    }
                }
            }
        }

        let reason = if map.is_empty() {
            "cache_empty"
        } else if !map
            .keys()
            .any(|k| k.model == norm_model && k.effort == norm_effort)
        {
            "model_or_effort_changed"
        } else if !map
            .keys()
            .any(|k| k.model == norm_model && k.effort == norm_effort && k.schema_sig == *schema_sig)
        {
            "tools_or_schema_changed"
        } else {
            "history_mismatch"
        };

        SessionLookup::Miss(reason)
    }

    /// Stores a completed conversation transcript hash -> `conversation_id`.
    pub fn store(
        &self,
        model: Option<&str>,
        effort: Option<&str>,
        schema_sig: &[u8; 32],
        messages: &[ChatMessage],
        conversation_id: String,
        cumulative_usage: ProviderUsage,
    ) {
        if self.max_entries == 0
            || self.ttl.is_zero()
            || messages.is_empty()
            || conversation_id.trim().is_empty()
        {
            return;
        }

        let prefix_hashes = compute_prefix_hashes(messages);
        let Some(&messages_hash) = prefix_hashes.last() else {
            return;
        };

        let sys_count = leading_system_count(messages);
        let body_hash = if sys_count > 0 && messages.len() > sys_count {
            compute_prefix_hashes(&messages[sys_count..]).pop()
        } else {
            None
        };

        let key = SessionKey {
            model: normalize_opt(model),
            effort: normalize_opt(effort),
            schema_sig: *schema_sig,
            messages_hash,
        };

        let now = Instant::now();
        let mut map = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        prune_expired(&mut map, now, self.ttl);
        // Only the latest tip of a conversation may be resumed; evict stale prefixes
        // so history edits or branches cleanly miss and fall back to stateless prompts.
        map.retain(|_, v| v.conversation_id != conversation_id);

        if !map.contains_key(&key) && map.len() >= self.max_entries {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }

        map.insert(
            key,
            CachedEntry {
                conversation_id,
                cumulative_usage,
                last_used: now,
                body_hash,
            },
        );
    }

    /// Removes all cached entries associated with `conversation_id`.
    pub fn invalidate_conversation(&self, conversation_id: &str) {
        let mut map = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.retain(|_, v| v.conversation_id != conversation_id);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn normalize_opt(s: Option<&str>) -> String {
    s.map(|v| v.trim().to_ascii_lowercase()).unwrap_or_default()
}

fn prune_expired(map: &mut HashMap<SessionKey, CachedEntry>, now: Instant, ttl: Duration) {
    map.retain(|_, v| now.saturating_duration_since(v.last_used) < ttl);
}

fn leading_system_count(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .take_while(|m| {
            let role = m.role.trim();
            role.eq_ignore_ascii_case("system") || role.eq_ignore_ascii_case("developer")
        })
        .count()
}

fn join_leading_system_text(sys_msgs: &[ChatMessage]) -> String {
    sys_msgs
        .iter()
        .filter_map(|m| m.content.as_ref().map(|c| c.as_text()))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn canonicalize_json_str(raw: &str) -> String {
    match serde_json::from_str::<Value>(raw) {
        Ok(val) => serde_json::to_string(&val).unwrap_or_else(|_| raw.to_string()),
        Err(_) => raw.to_string(),
    }
}

fn compute_prefix_hashes(messages: &[ChatMessage]) -> Vec<[u8; 32]> {
    let mut out = Vec::with_capacity(messages.len());
    let mut hasher = Sha256::new();

    for (idx, msg) in messages.iter().enumerate() {
        hasher.update((idx as u64).to_le_bytes());
        update_field(&mut hasher, b"role", msg.role.trim().as_bytes());
        update_opt_field(&mut hasher, b"name", msg.name.as_deref());
        update_opt_field(&mut hasher, b"tool_call_id", msg.tool_call_id.as_deref());

        let text = msg
            .content
            .as_ref()
            .map(|c| c.as_text())
            .unwrap_or_default();
        update_field(&mut hasher, b"content", text.as_bytes());

        if let Some(calls) = &msg.tool_calls {
            hasher.update(b"tc:");
            hasher.update((calls.len() as u64).to_le_bytes());
            for call in calls {
                update_field(&mut hasher, b"id", call.id.as_bytes());
                update_field(&mut hasher, b"fn", call.function.name.as_bytes());
                let canon_args = canonicalize_json_str(&call.function.arguments);
                update_field(&mut hasher, b"args", canon_args.as_bytes());
            }
        } else {
            hasher.update(b"tc:0");
        }

        out.push(hasher.clone().finalize().into());
    }

    out
}

fn update_field(hasher: &mut Sha256, tag: &[u8], data: &[u8]) {
    hasher.update(tag);
    hasher.update(b"=");
    hasher.update((data.len() as u64).to_le_bytes());
    hasher.update(data);
    hasher.update(b";");
}

fn update_opt_field(hasher: &mut Sha256, tag: &[u8], opt: Option<&str>) {
    match opt {
        Some(val) => update_field(hasher, tag, val.as_bytes()),
        None => {
            hasher.update(tag);
            hasher.update(b"=NONE;");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openai::{FunctionCall, FunctionDefinition, MessageContent, ToolCall};
    use serde_json::json;

    fn msg(role: &str, text: &str) -> ChatMessage {
        ChatMessage {
            role: role.to_string(),
            content: Some(MessageContent::Text(text.to_string())),
            name: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    fn expect_hit(res: SessionLookup) -> SessionHit {
        match res {
            SessionLookup::Hit(hit) => hit,
            SessionLookup::Miss(reason) => panic!("expected cache hit, got miss ({reason})"),
        }
    }

    fn is_miss(res: &SessionLookup) -> bool {
        matches!(res, SessionLookup::Miss(_))
    }

    #[test]
    fn hits_on_appended_user_and_multi_tool_messages() {
        let cache = SessionCache::new(8, Duration::from_secs(60));
        let sig = SessionCache::hash_schema_context(None, None);

        let turn1 = vec![msg("user", "Hello"), msg("assistant", "Hi there!")];
        cache.store(
            Some("gemini-helium"),
            Some("low"),
            &sig,
            &turn1,
            "conv-1".to_string(),
            ProviderUsage {
                input_tokens: 100,
                output_tokens: 20,
                total_tokens: 120,
                ..ProviderUsage::default()
            },
        );

        let turn2_req = vec![
            msg("user", "Hello"),
            msg("assistant", "Hi there!"),
            msg("user", "What's 2+2?"),
        ];
        let hit = expect_hit(cache.take_longest_prefix(
            Some("gemini-helium"),
            Some("low"),
            &sig,
            &turn2_req,
            true,
        ));
        assert_eq!(hit.conversation_id, "conv-1");
        assert_eq!(hit.split_index, 2);
        assert_eq!(hit.prev_usage.input_tokens, 100);
        assert_eq!(hit.match_kind, "exact");
        assert!(hit.system_prompt_updated.is_none());

        let mut turn3 = turn2_req;
        turn3.push(ChatMessage {
            role: "assistant".to_string(),
            content: None,
            name: None,
            tool_calls: Some(vec![ToolCall {
                id: "call_1".to_string(),
                call_type: "function".to_string(),
                function: FunctionCall {
                    name: "calc".to_string(),
                    arguments: "{\"expr\":\"2+2\"}".to_string(),
                },
            }]),
            tool_call_id: None,
        });
        cache.store(
            Some("gemini-helium"),
            Some("low"),
            &sig,
            &turn3,
            "conv-1".to_string(),
            ProviderUsage::default(),
        );

        let mut turn4_req = turn3;
        turn4_req.push(ChatMessage {
            role: "tool".to_string(),
            content: Some(MessageContent::Text("4".to_string())),
            name: Some("calc".to_string()),
            tool_calls: None,
            tool_call_id: Some("call_1".to_string()),
        });
        turn4_req.push(msg("user", "Double check it"));

        let hit2 = expect_hit(cache.take_longest_prefix(
            Some("gemini-helium"),
            Some("low"),
            &sig,
            &turn4_req,
            true,
        ));
        assert_eq!(hit2.split_index, 4);
    }

    #[test]
    fn canonicalizes_tool_call_arguments_for_cache_hits() {
        let cache = SessionCache::new(8, Duration::from_secs(60));
        let sig = SessionCache::hash_schema_context(None, None);

        let turn1 = vec![
            msg("user", "Find weather"),
            ChatMessage {
                role: "assistant".to_string(),
                content: None,
                name: None,
                tool_calls: Some(vec![ToolCall {
                    id: "call_1".to_string(),
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name: "get_weather".to_string(),
                        arguments: r#"{"city":"Paris","units":"metric"}"#.to_string(),
                    },
                }]),
                tool_call_id: None,
            },
        ];
        cache.store(
            Some("gemini-helium"),
            Some("low"),
            &sig,
            &turn1,
            "conv-canon".to_string(),
            ProviderUsage::default(),
        );

        // Client re-serializes arguments with spaces and reversed key order.
        let turn2 = vec![
            msg("user", "Find weather"),
            ChatMessage {
                role: "assistant".to_string(),
                content: None,
                name: None,
                tool_calls: Some(vec![ToolCall {
                    id: "call_1".to_string(),
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name: "get_weather".to_string(),
                        arguments: r#"{ "units": "metric", "city": "Paris" }"#.to_string(),
                    },
                }]),
                tool_call_id: None,
            },
            ChatMessage {
                role: "tool".to_string(),
                content: Some(MessageContent::Text("18C".to_string())),
                name: Some("get_weather".to_string()),
                tool_calls: None,
                tool_call_id: Some("call_1".to_string()),
            },
        ];
        let hit = expect_hit(cache.take_longest_prefix(
            Some("gemini-helium"),
            Some("low"),
            &sig,
            &turn2,
            true,
        ));
        assert_eq!(hit.conversation_id, "conv-canon");
        assert_eq!(hit.match_kind, "exact");
    }

    #[test]
    fn hits_on_leading_system_prompt_drift_without_colliding_new_chats() {
        let cache = SessionCache::new(8, Duration::from_secs(60));
        let sig = SessionCache::hash_schema_context(None, None);

        let turn1 = vec![
            msg("system", "Time: 10:00"),
            msg("user", "Hi"),
            msg("assistant", "Hello!"),
        ];
        cache.store(
            Some("gemini-helium"),
            Some("low"),
            &sig,
            &turn1,
            "conv-sys".to_string(),
            ProviderUsage::default(),
        );

        // Brand-new chat with updated system prompt MUST miss (no non-system message match).
        let brand_new = vec![msg("system", "Time: 10:05"), msg("user", "Completely new")];
        assert!(is_miss(&cache.take_longest_prefix(
            Some("gemini-helium"),
            Some("low"),
            &sig,
            &brand_new,
            true,
        )));

        // Continuation of the same chat with updated system timestamp MUST hit via system_drift.
        let continued = vec![
            msg("system", "Time: 10:05"),
            msg("user", "Hi"),
            msg("assistant", "Hello!"),
            msg("user", "How are you?"),
        ];
        let hit = expect_hit(cache.take_longest_prefix(
            Some("gemini-helium"),
            Some("low"),
            &sig,
            &continued,
            true,
        ));
        assert_eq!(hit.conversation_id, "conv-sys");
        assert_eq!(hit.split_index, 3);
        assert_eq!(hit.match_kind, "system_drift");
        assert_eq!(hit.system_prompt_updated.as_deref(), Some("Time: 10:05"));

        // Non-system edit still misses cleanly.
        cache.store(
            Some("gemini-helium"),
            Some("low"),
            &sig,
            &turn1,
            "conv-sys-2".to_string(),
            ProviderUsage::default(),
        );
        let body_edited = vec![
            msg("system", "Time: 10:05"),
            msg("user", "Hi edited"),
            msg("assistant", "Hello!"),
            msg("user", "How are you?"),
        ];
        assert!(matches!(
            cache.take_longest_prefix(
                Some("gemini-helium"),
                Some("low"),
                &sig,
                &body_edited,
                true,
            ),
            SessionLookup::Miss("history_mismatch")
        ));
    }

    #[test]
    fn misses_on_model_effort_schema_or_history_edit() {
        let cache = SessionCache::new(8, Duration::from_secs(60));
        let sig1 = SessionCache::hash_schema_context(None, None);
        let tool = vec![ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "ping".to_string(),
                description: None,
                parameters: Some(json!({"type":"object"})),
            },
        }];
        let sig2 = SessionCache::hash_schema_context(Some(&tool), None);

        let turn1 = vec![msg("user", "Hello"), msg("assistant", "Hi")];
        cache.store(
            Some("gemini-helium"),
            Some("low"),
            &sig1,
            &turn1,
            "conv-1".to_string(),
            ProviderUsage::default(),
        );

        let turn2 = vec![
            msg("user", "Hello"),
            msg("assistant", "Hi"),
            msg("user", "Next"),
        ];
        assert!(matches!(
            cache.take_longest_prefix(Some("gemini-4-neon"), Some("low"), &sig1, &turn2, true),
            SessionLookup::Miss("model_or_effort_changed")
        ));
        assert!(matches!(
            cache.take_longest_prefix(Some("gemini-helium"), Some("high"), &sig1, &turn2, true),
            SessionLookup::Miss("model_or_effort_changed")
        ));
        assert!(matches!(
            cache.take_longest_prefix(Some("gemini-helium"), Some("low"), &sig2, &turn2, true),
            SessionLookup::Miss("tools_or_schema_changed")
        ));
        let edited = vec![
            msg("user", "Hello (edited)"),
            msg("assistant", "Hi"),
            msg("user", "Next"),
        ];
        assert!(matches!(
            cache.take_longest_prefix(Some("gemini-helium"), Some("low"), &sig1, &edited, true),
            SessionLookup::Miss("history_mismatch")
        ));
    }

    #[test]
    fn advancing_conversation_evicts_earlier_prefixes_for_branches() {
        let cache = SessionCache::new(8, Duration::from_secs(60));
        let sig = SessionCache::hash_schema_context(None, None);

        let turn1 = vec![msg("user", "U1"), msg("assistant", "A1")];
        cache.store(
            Some("gemini-helium"),
            Some("low"),
            &sig,
            &turn1,
            "conv-1".to_string(),
            ProviderUsage::default(),
        );

        let turn2 = vec![
            msg("user", "U1"),
            msg("assistant", "A1"),
            msg("user", "U2"),
            msg("assistant", "A2"),
        ];
        cache.store(
            Some("gemini-helium"),
            Some("low"),
            &sig,
            &turn2,
            "conv-1".to_string(),
            ProviderUsage::default(),
        );
        assert_eq!(cache.len(), 1);

        // Editing U2 branches from [U1, A1], which must miss instead of resuming conv-1.
        let branched = vec![
            msg("user", "U1"),
            msg("assistant", "A1"),
            msg("user", "U2 edited"),
        ];
        assert!(is_miss(&cache.take_longest_prefix(
            Some("gemini-helium"),
            Some("low"),
            &sig,
            &branched,
            true,
        )));

        // Advancing the linear conversation still hits the latest tip.
        let linear = vec![
            msg("user", "U1"),
            msg("assistant", "A1"),
            msg("user", "U2"),
            msg("assistant", "A2"),
            msg("user", "U3"),
        ];
        let hit = expect_hit(cache.take_longest_prefix(
            Some("gemini-helium"),
            Some("low"),
            &sig,
            &linear,
            true,
        ));
        assert_eq!(hit.conversation_id, "conv-1");
        assert_eq!(hit.split_index, 4);
    }

    #[test]
    fn claim_on_hit_prevents_reuse_before_store() {
        let cache = SessionCache::new(8, Duration::from_secs(60));
        let sig = SessionCache::hash_schema_context(None, None);

        let turn1 = vec![msg("user", "U1"), msg("assistant", "A1")];
        cache.store(
            Some("gemini-helium"),
            Some("low"),
            &sig,
            &turn1,
            "conv-1".to_string(),
            ProviderUsage::default(),
        );

        let req = vec![msg("user", "U1"), msg("assistant", "A1"), msg("user", "U2")];
        assert!(matches!(
            cache.take_longest_prefix(Some("gemini-helium"), Some("low"), &sig, &req, true),
            SessionLookup::Hit(_)
        ));
        // Second lookup before store (concurrent request or aborted turn) must miss.
        assert!(is_miss(&cache.take_longest_prefix(
            Some("gemini-helium"),
            Some("low"),
            &sig,
            &req,
            true,
        )));
    }

    #[test]
    fn enforces_lru_eviction_and_invalidation() {
        let cache = SessionCache::new(2, Duration::from_secs(60));
        let sig = SessionCache::hash_schema_context(None, None);

        cache.store(
            None,
            None,
            &sig,
            &[msg("user", "A"), msg("assistant", "1")],
            "c1".to_string(),
            ProviderUsage::default(),
        );
        cache.store(
            None,
            None,
            &sig,
            &[msg("user", "B"), msg("assistant", "2")],
            "c2".to_string(),
            ProviderUsage::default(),
        );
        assert_eq!(cache.len(), 2);

        cache.store(
            None,
            None,
            &sig,
            &[msg("user", "C"), msg("assistant", "3")],
            "c3".to_string(),
            ProviderUsage::default(),
        );
        assert_eq!(cache.len(), 2);

        cache.invalidate_conversation("c3");
        assert_eq!(cache.len(), 1);
    }
}
