//! Local-first creation journal. The task and its queued create are committed together.
//! Once a request may have reached Feishu it is never sent a second time.
use super::*;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all="camelCase")]
pub(crate) struct AutoCreate {
    local_id:String,
    scope:Scope,
    desired:LocalTask,
    cloud_id:Option<String>,
}
#[derive(Serialize)]
#[serde(rename_all="camelCase")]
pub(crate) struct AutoStatus { pub queued:i64, pub attention:i64 }
pub(crate) fn status(c:&Connection)->Result<AutoStatus,String>{
    let queued=c.query_row("SELECT count(*) FROM local_auto_creates WHERE state='queued'",[],|r|r.get(0)).map_err(error)?;
    let creates:i64=c.query_row("SELECT count(*) FROM local_auto_creates WHERE state IN ('uncertain','blocked','restoreReview')",[],|r|r.get(0)).map_err(error)?;
    let updates:i64=c.query_row("SELECT count(*) FROM local_sync_operations WHERE state IN ('pending','conflict')",[],|r|r.get(0)).map_err(error)?;
    Ok(AutoStatus{queued,attention:creates+updates})
}
impl AutoCreate {
    pub(crate) fn local_id(&self)->&str{&self.local_id}
    pub(crate) fn content(&self)->Result<serde_json::Value,String>{serde_json::to_value(Content::from(&self.desired)).map_err(error)}
    pub(crate) fn status(&self)->&'static str{match self.desired.progress{0=>"未开始",100=>"已完成",_=>"进行中"}}
}

pub(crate) fn initialize(c:&Connection)->Result<(),String>{
    c.execute_batch("CREATE TABLE IF NOT EXISTS local_auto_scope(id INTEGER PRIMARY KEY CHECK(id=1),scope TEXT);CREATE TABLE IF NOT EXISTS local_auto_creates(local_id TEXT PRIMARY KEY,scope TEXT NOT NULL,data TEXT NOT NULL,state TEXT NOT NULL,cloud_id TEXT);").map_err(error)
}
pub(crate) fn set_scope(c:&Connection,inspection:Option<&crate::feishu::SyncInspection>)->Result<(),String>{
    let scope=inspection.map(|read|{
        if !read.complete||!read.read_only {return Err("飞书读取不完整，不能启用自动上传".into());}
        let scope=scope_from_inspection(read);
        if !valid_scope(&scope){return Err("飞书身份或目标不完整".into());}
        serde_json::to_string(&scope).map_err(error)
    }).transpose()?;
    c.execute("INSERT INTO local_auto_scope(id,scope) VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET scope=excluded.scope",[scope]).map_err(error)?;
    Ok(())
}
pub(crate) fn capture_new(c:&Connection,task:&LocalTask)->Result<(),String>{
    let scope:Option<String>=c.query_row("SELECT scope FROM local_auto_scope WHERE id=1",[],|r|r.get(0)).optional().map_err(error)?.flatten();
    let Some(scope)=scope else {return Ok(());};
    let parsed:Scope=serde_json::from_str(&scope).map_err(error)?;
    let intent=AutoCreate{local_id:task.id.clone(),scope:parsed,desired:task.clone(),cloud_id:None};
    c.execute("INSERT INTO local_auto_creates(local_id,scope,data,state) VALUES(?1,?2,?3,'queued')",params![task.id,scope,serde_json::to_string(&intent).map_err(error)?]).map_err(error)?;
    Ok(())
}
pub(crate) fn queued(c:&Connection,scope:&Scope)->Result<Vec<AutoCreate>,String>{
    let mut q=c.prepare("SELECT data FROM local_auto_creates WHERE scope=?1 AND state='queued' ORDER BY rowid LIMIT 20").map_err(error)?;
    let rows=q.query_map([serde_json::to_string(scope).map_err(error)?],|r|r.get::<_,String>(0)).map_err(error)?
        .map(|r|serde_json::from_str(&r.map_err(error)?).map_err(error)).collect();
    rows
}
pub(crate) fn claim(c:&mut Connection,intent:&AutoCreate)->Result<bool,String>{
    let tx=c.transaction_with_behavior(TransactionBehavior::Immediate).map_err(error)?;
    let task=get_task(&tx,&intent.local_id)?.ok_or("本地任务不存在")?;
    if task.trashed {
        tx.execute("UPDATE local_auto_creates SET state='cancelled' WHERE local_id=?1 AND state='queued'",[&intent.local_id]).map_err(error)?;
        tx.commit().map_err(error)?;
        return Ok(false);
    }
    let count=tx.execute("UPDATE local_auto_creates SET state='uncertain' WHERE local_id=?1 AND scope=?2 AND state='queued'",params![intent.local_id,serde_json::to_string(&intent.scope).map_err(error)?]).map_err(error)?;
    tx.commit().map_err(error)?;
    Ok(count==1)
}
pub(crate) fn unsent(c:&Connection,id:&str,reason:&str)->Result<(),String>{
    c.execute("UPDATE local_auto_creates SET state='blocked' WHERE local_id=?1 AND state='uncertain'",[id]).map_err(error)?;
    let _=reason; // Error is reported by the worker; no request was sent.
    Ok(())
}
pub(crate) fn cloud_id(c:&Connection,id:&str,cloud_id:&str)->Result<(),String>{
    if cloud_id.is_empty()||!cloud_id.chars().all(|v|v.is_ascii_alphanumeric()){return Err("飞书创建响应缺少有效记录编号".into());}
    c.execute("UPDATE local_auto_creates SET cloud_id=?1 WHERE local_id=?2 AND state='uncertain'",params![cloud_id,id]).map_err(error)?;
    Ok(())
}
pub(crate) fn finish(c:&mut Connection,intent:&AutoCreate,read:&crate::feishu::SyncInspection)->Result<bool,String>{
    if !read.complete||!read.read_only||scope_from_inspection(read)!=intent.scope{return Ok(false);}
    let tx=c.transaction_with_behavior(TransactionBehavior::Immediate).map_err(error)?;
    let cloud_id:Option<String>=tx.query_row("SELECT cloud_id FROM local_auto_creates WHERE local_id=?1 AND state='uncertain'",[&intent.local_id],|r|r.get(0)).optional().map_err(error)?.flatten();
    let Some(cloud_id)=cloud_id else{return Ok(false);};
    let Some(cloud)=read.records.iter().find(|v|v.record_id==cloud_id) else{return Ok(false);};
    let content=Content::from(&intent.desired);
    let expected_status=match intent.desired.progress{0=>"未开始",100=>"已完成",_=>"进行中"};
    if cloud.modified_at.is_none()||cloud.shared_fields!=serde_json::to_value(&content).map_err(error)?||cloud.status!=expected_status {return Ok(false);}
    let connection=register(&tx,&intent.scope)?;
    let baseline=Baseline{content,local_evidence:Evidence{modified_at:intent.desired.content_modified_at,source:TimeSource::LocalClock,version:Some(intent.desired.revision.to_string())},cloud_evidence:Evidence{modified_at:cloud.modified_at,source:TimeSource::PlatformSystem,version:cloud.modified_at.map(|v|v.to_string())}};
    let link=Link{local_id:intent.local_id.clone(),cloud_id:cloud_id.clone(),baseline:Some(baseline),last_successful_sync_at:Some(content_now()?)};
    tx.execute("INSERT INTO local_sync_links(connection_id,local_id,cloud_id,data) VALUES(?1,?2,?3,?4)",params![connection,link.local_id,link.cloud_id,serde_json::to_string(&link).map_err(error)?]).map_err(error)?;
    tx.execute("UPDATE local_auto_creates SET state='completed' WHERE local_id=?1",[&intent.local_id]).map_err(error)?;
    tx.commit().map_err(error)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn read()->crate::feishu::SyncInspection{crate::feishu::SyncInspection{read_only:true,complete:true,account_name:"示例用户".into(),subject_id:"cli_demo:user".into(),app_id:"cli_demo".into(),app_token:"base_demo".into(),table_id:"tbl_demo".into(),checked_at:1792600000000,records:vec![],conditional_write_verified:false,warnings:vec![]}}
    #[test]
    fn new_local_task_and_create_intent_commit_together_and_never_claim_twice(){
        let mut db=LocalWorkspace::open(std::path::Path::new(":memory:")).unwrap();
        let inspection=read();set_scope(&db.connection,Some(&inspection)).unwrap();
        let task=db.save(SaveTask{id:None,expected_revision:None,title:"示例任务".into(),detail:"一般说明".into(),progress:42,quadrant:"in".into(),today:false,start_date:None,planned_date:None}).unwrap().tasks.remove(0);
        let scope=scope_from_inspection(&inspection);
        let intent=queued(&db.connection,&scope).unwrap().remove(0);
        assert_eq!(intent.local_id(),task.id);
        assert!(claim(&mut db.connection,&intent).unwrap());
        assert!(!claim(&mut db.connection,&intent).unwrap());
        assert!(queued(&db.connection,&scope).unwrap().is_empty());
        assert_eq!(status(&db.connection).unwrap().attention,1);
        cloud_id(&db.connection,intent.local_id(),"recCreated").unwrap();
        let mut after=read();after.records.push(crate::feishu::SyncRecordTime{shared_fields:intent.content().unwrap(),record_id:"recCreated".into(),title:task.title.clone(),progress:42,status:"进行中".into(),planned_date:None,modified_at:Some(1792600000001),time_source:"platformSystem".into()});
        assert!(finish(&mut db.connection,&intent,&after).unwrap());
        assert_eq!(status(&db.connection).unwrap().attention,0);
        assert_eq!(existing_links(&db.connection,&scope).unwrap().len(),1);
    }
}
