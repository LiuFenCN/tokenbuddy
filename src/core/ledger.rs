//! 台账的唯一写入动作：把一次变更合并进实体并追加事件。
//!
//! 三个入口共用它 —— `record.update`（用户明说）、候选采纳（人点了确认）、
//! 托管档自动采纳（模型抽取 + 无人值守）。合并规则只写一遍，否则
//! "工具记的和队列记的"迟早会长出两套语义。

use serde_json::{Map, Value};

use crate::store::{EntityEventRow, EntityRow, Store, StoreError};

pub fn entity_id(kind: &str, name: &str) -> String {
    format!("{kind}:{name}")
}

/// 审批规则在台账里的可读主体名。规则键本身带工具前缀，不适合直接显示。
pub fn approval_rule_entity_name(tool_name: &str, identity: &str) -> String {
    format!("{tool_name} · {identity}")
}

/// 审批规则写入台账时保留的结构化字段；流水页可据此复核工具与参数身份。
pub fn approval_rule_patch(
    rule_key: &str,
    tool_name: &str,
    identity: &str,
    action: &str,
) -> Map<String, Value> {
    let mut patch = Map::new();
    patch.insert("ruleKey".into(), Value::String(rule_key.to_string()));
    patch.insert("toolName".into(), Value::String(tool_name.to_string()));
    patch.insert("identity".into(), Value::String(identity.to_string()));
    patch.insert("action".into(), Value::String(action.to_string()));
    patch
}

/// 读旧行 → 合并 attrs（null 删键）→ 写实体 + 追加一条事件。
#[allow(clippy::too_many_arguments)]
pub fn apply_change(
    store: &mut dyn Store,
    kind: &str,
    name: &str,
    body: &str,
    patch: &Map<String, Value>,
    status: Option<&str>,
    source: &str,
    actor: &str,
    dept: &str,
    run_id: Option<&str>,
    now: i64,
) -> Result<EntityRow, StoreError> {
    let id = entity_id(kind, name);
    let old = store
        .entities(Some(kind), Some(name), 200)?
        .into_iter()
        .find(|e| e.id == id);
    let mut attrs: Map<String, Value> = old
        .as_ref()
        .and_then(|e| serde_json::from_str::<Value>(&e.attrs).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    for (k, v) in patch {
        if v.is_null() {
            attrs.remove(k);
        } else {
            attrs.insert(k.clone(), v.clone());
        }
    }
    let attrs_text =
        serde_json::to_string(&Value::Object(attrs)).unwrap_or_else(|_| "{}".into());
    let row = EntityRow {
        id: id.clone(),
        kind: kind.to_string(),
        name: name.to_string(),
        attrs: attrs_text,
        status: status
            .map(str::to_string)
            .or_else(|| old.as_ref().map(|e| e.status.clone()))
            .unwrap_or_else(|| "active".into()),
        dept: if dept.trim().is_empty() {
            old.as_ref().map(|e| e.dept.clone()).unwrap_or_default()
        } else {
            dept.trim().to_string()
        },
        created_at: old.as_ref().map(|e| e.created_at).unwrap_or(now),
        updated_at: now,
    };
    let ev = EntityEventRow {
        id: format!("eev_{}", uuid::Uuid::now_v7().simple()),
        entity_id: id,
        kind: "update".into(),
        body: body.to_string(),
        payload: (!patch.is_empty())
            .then(|| serde_json::to_string(&Value::Object(patch.clone())).ok())
            .flatten(),
        source: source.to_string(),
        actor: actor.to_string(),
        run_id: run_id.map(str::to_string),
        at: now,
    };
    store.upsert_entity(&row, &ev)?;
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entity_id_is_readable() {
        assert_eq!(entity_id("资产", "相机"), "资产:相机");
    }
}

