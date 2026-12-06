//! Structured completion notes from a local harness. No cloud access occurs here.
use super::*;
use serde_json::{json, Value};

pub(super) fn initialize(c: &Connection) -> Result<(), String> {
    c.execute_batch("CREATE TABLE IF NOT EXISTS local_agent_completions (
        idem_key TEXT PRIMARY KEY, id TEXT NOT NULL UNIQUE, request TEXT NOT NULL,
        result TEXT NOT NULL, task_id TEXT NOT NULL, created_at INTEGER NOT NULL
    );").map_err(error)
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Completion {
    source: String,
    title: String,
    summary: String,
    #[serde(default)]
    external_task_id: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
}

fn valid_key(s: &str) -> bool {
    (16..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl LocalWorkspace {
    pub(super) fn ingest_completion(&mut self, key: &str, input: Completion) -> Result<Value, String> {
        if !valid_key(key) || input.source.is_empty() || input.source.len() > 32
            || !input.source.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || input.title.trim().is_empty() || input.title.chars().count() > 200
            || input.summary.trim().is_empty() || input.summary.chars().count() > 3000
            || input.external_task_id.as_deref().is_some_and(|s| !valid_id(s))
            || input.task_id.as_deref().is_some_and(|s| !valid_id(s)) {
            return Err("invalid_completion".into());
        }
        let request = serde_json::to_string(&input).map_err(error)?;
        let tx = self.connection.transaction_with_behavior(TransactionBehavior::Immediate).map_err(error)?;
        let prior: Option<(String,String)> = tx.query_row(
            "SELECT request,result FROM local_agent_completions WHERE idem_key=?1", [key],
            |r| Ok((r.get(0)?,r.get(1)?))).optional().map_err(error)?;
        if let Some((old, result)) = prior {
            if old != request { return Err("idempotency_conflict".into()); }
            return serde_json::from_str(&result).map_err(error);
        }
        let before = input.task_id.as_deref().map(|id|get_task(&tx,id)).transpose()?.flatten();
        if input.task_id.is_some() && before.is_none() { return Err("task_not_found".into()); }
        if before.as_ref().is_some_and(|task| task.trashed) { return Err("task_trashed".into()); }
        if before.as_ref().is_some_and(|task| task.title != input.title.trim()) { return Err("task_mismatch".into()); }
        let mut after = if let Some(task) = &before {
            let mut task = task.clone();
            let note = format!("[{} 完成纪要]\n{}",input.source,input.summary.trim());
            task.detail = if task.detail.trim().is_empty() { note } else { format!("{}\n\n{}",task.detail,note) };
            if task.detail.chars().count() > 10000 { return Err("detail_too_long".into()); }
            task.progress = 100;
            task
        } else {
            LocalTask {
                id: tx.query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0)).map_err(error)?,
                title: input.title.trim().into(), detail: input.summary.trim().into(),
                progress: 100, quadrant: "in".into(), today: false,
                start_date: None, planned_date: None, trashed: false,
                revision: 0, content_modified_at: None,
            }
        };
        after.revision = next_revision(&tx)?;
        after.content_modified_at = Some(content_now()?);
        put(&tx, &after)?;
        if before.is_none() { sync_preview::auto::capture_new(&tx,&after)?; }
        log(&tx, &before, &after, "记录 Agent 完成纪要")?;
        let operation_id: String = tx.query_row("SELECT 'agt_' || lower(hex(randomblob(16)))", [], |r|r.get(0)).map_err(error)?;
        let result = json!({"status":"recorded","operationId":operation_id,
            "task":{"id":after.id,"title":after.title,"progress":100,"revision":after.revision},
            "action":if before.is_some(){"updated"}else{"created"},
            "cloudSync":"handledByExistingSettings"});
        tx.execute("INSERT INTO local_agent_completions(idem_key,id,request,result,task_id,created_at) VALUES(?1,?2,?3,?4,?5,?6)",
            params![key,operation_id,request,result.to_string(),after.id,content_now()?]).map_err(error)?;
        tx.commit().map_err(error)?;
        Ok(result)
    }

    pub(super) fn agent_operation(&self, id: &str) -> Result<Option<Value>, String> {
        let result: Option<String> = self.connection.query_row(
            "SELECT result FROM local_agent_completions WHERE id=?1",[id],|r|r.get(0)).optional().map_err(error)?;
        result.map(|s|serde_json::from_str(&s).map_err(error)).transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn completion(task_id:Option<String>) -> Completion {
        Completion {source:"codex".into(),title:"整理发布说明".into(),
            summary:"完成说明；验证本地构建。".into(),external_task_id:Some("run_123".into()),task_id}
    }

    #[test]
    fn creates_completed_task_once_for_retried_request() {
        let mut db=LocalWorkspace::open(std::path::Path::new(":memory:")).unwrap();
        let first=db.ingest_completion("codex-run-123456789",completion(None)).unwrap();
        let second=db.ingest_completion("codex-run-123456789",completion(None)).unwrap();
        assert_eq!(first,second);
        let tasks=db.snapshot().unwrap().tasks;
        assert_eq!(tasks.len(),1);
        assert_eq!(tasks[0].progress,100);
        assert_eq!(tasks[0].detail,"完成说明；验证本地构建。");
        assert_eq!(db.agent_operation(first["operationId"].as_str().unwrap()).unwrap(),Some(first));
        assert_eq!(db.ingest_completion("codex-run-123456789",Completion{summary:"另一份纪要".into(),..completion(None)}).unwrap_err(),"idempotency_conflict");
    }

    #[test]
    fn updates_named_task_without_erasing_earlier_detail() {
        let mut db=LocalWorkspace::open(std::path::Path::new(":memory:")).unwrap();
        let existing=db.save(SaveTask{id:None,expected_revision:None,title:"整理发布说明".into(),
            detail:"原始要求".into(),progress:40,quadrant:"in".into(),today:false,
            start_date:None,planned_date:None}).unwrap().tasks.remove(0);
        let result=db.ingest_completion("codex-run-987654321",completion(Some(existing.id.clone()))).unwrap();
        assert_eq!(result["action"],"updated");
        let task=db.snapshot().unwrap().tasks.remove(0);
        assert_eq!(task.progress,100);
        assert!(task.detail.starts_with("原始要求\n\n[codex 完成纪要]"));
        assert_eq!(db.ingest_completion("codex-run-999999999",Completion{title:"另一任务".into(),..completion(Some(existing.id))}).unwrap_err(),"task_mismatch");
    }
}
