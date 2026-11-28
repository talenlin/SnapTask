//! Local-first floating task writes and their durable Feishu outbox.
use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all="camelCase")]
pub(crate) struct FloatingLocalWrite {
    pub id:i64,
    pub target:String,
    pub subject:String,
    pub local_id:String,
    pub base:Option<Task>,
    pub desired:Task,
    pub cloud_id:Option<String>,
}
#[derive(Serialize)]
#[serde(rename_all="camelCase")]
pub(crate) struct FloatingOutboxStatus {pub(crate) pending:i64,pub(crate) attention:i64}

fn subject_key(target:&str)->String{format!("feishu.floating.subject.{target}")}
fn replace_local_task(c:&Connection,task:&Task,source:&str)->Result<(),String>{
    c.execute("INSERT INTO tasks(id,title,detail,progress,quadrant,status,today,planned_date,updated_at,source) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10) ON CONFLICT(id) DO UPDATE SET title=excluded.title,detail=excluded.detail,progress=excluded.progress,quadrant=excluded.quadrant,status=excluded.status,today=excluded.today,planned_date=excluded.planned_date,updated_at=excluded.updated_at,source=excluded.source",params![task.id,task.title,task.detail,task.progress,task.quadrant,task.status,task.today as i64,task.planned_date,task.updated_at,source]).map_err(|e|e.to_string())?;
    for table in ["task_search","task_search_v2"] {
        c.execute(&format!("DELETE FROM {table} WHERE task_id=?1"),[&task.id]).map_err(|e|e.to_string())?;
        c.execute(&format!("INSERT INTO {table}(task_id,title,detail) VALUES(?1,?2,?3)"),params![task.id,task.title,task.detail]).map_err(|e|e.to_string())?;
    }
    Ok(())
}
fn remove_local_task(c:&Connection,id:&str)->Result<(),String>{
    for table in ["task_search","task_search_v2"] {c.execute(&format!("DELETE FROM {table} WHERE task_id=?1"),[id]).map_err(|e|e.to_string())?;}
    c.execute("DELETE FROM tasks WHERE id=?1",[id]).map_err(|e|e.to_string())?;
    Ok(())
}
fn load(c:&Connection,id:i64)->Result<(FloatingLocalWrite,String),String>{
    let (body,state):(String,String)=c.query_row("SELECT body,state FROM floating_local_writes WHERE id=?1",[id],|r|Ok((r.get(0)?,r.get(1)?))).map_err(|e|e.to_string())?;
    Ok((serde_json::from_str(&body).map_err(|e|e.to_string())?,state))
}
impl Storage {
    pub(crate) fn set_floating_subject(&self,target:&str,subject:&str)->Result<(),String>{
        if target.is_empty()||subject.is_empty(){return Err("飞书身份信息不完整".into());}
        self.set_setting(&subject_key(target),subject)
    }
    pub(crate) fn enqueue_floating_local(&mut self,input:&ConfirmInput,target:&str)->Result<FloatingLocalWrite,String>{
        if target.is_empty(){return Err("飞书目标未配置".into());}
        let tx=self.connection.transaction().map_err(|e|e.to_string())?;
        let current=input.task_id.as_ref().map(|id|{
            tx.query_row("SELECT id,title,detail,progress,quadrant,status,today,planned_date,updated_at FROM tasks WHERE id=?1 AND source IN ('feishu','feishu-local')",[id],row_to_task).optional().map_err(|e|e.to_string())?
                .ok_or_else(||"本地任务不存在，请刷新后重试".to_string())
        }).transpose()?;
        if let Some(task)=&current {
            if crate::remote_task_changed(input,task){return Err("本地任务已变化，请重新分析".into());}
        }
        let previous=if let Some(task)=&current {
            tx.query_row("SELECT body FROM floating_local_writes WHERE target=?1 AND local_id=?2 AND state='queued' ORDER BY id DESC LIMIT 1",params![target,task.id],|r|r.get::<_,String>(0)).optional().map_err(|e|e.to_string())?.map(|value|serde_json::from_str::<FloatingLocalWrite>(&value).map_err(|e|e.to_string())).transpose()?
        }else{None};
        let in_flight=if previous.is_none(){
            current.as_ref().map(|task|tx.query_row("SELECT body FROM floating_local_writes WHERE target=?1 AND local_id=?2 AND state='uncertain' ORDER BY id DESC LIMIT 1",params![target,task.id],|r|r.get::<_,String>(0)).optional().map_err(|e|e.to_string()).and_then(|v|v.map(|text|serde_json::from_str::<FloatingLocalWrite>(&text).map_err(|e|e.to_string())).transpose())).transpose()?.flatten()
        }else{None};
        let id=if let Some(task)=&current {task.id.clone()}else{format!("local-{}",tx.query_row("SELECT lower(hex(randomblob(16)))",[],|r|r.get::<_,String>(0)).map_err(|e|e.to_string())?)};
        let mut desired=if let Some(task)=current.clone(){task}else{
            Task{id:id.clone(),title:input.temporary_title.as_deref().unwrap_or("").trim().into(),detail:input.description.trim().into(),progress:input.progress,quadrant:input.quadrant.clone().unwrap_or_default(),status:String::new(),today:input.today,planned_date:None,updated_at:now()}
        };
        desired.progress=input.progress;
        desired.status=crate::desired_status(input.progress).into();
        if input.change_planned_date {desired.planned_date=input.planned_date.clone();}
        desired.updated_at=now();
        let base=if let Some(previous)=&previous {previous.base.clone()}else if let Some(in_flight)=&in_flight {Some(in_flight.desired.clone())}else{current};
        let subject=if let Some(earlier)=previous.as_ref().or(in_flight.as_ref()){earlier.subject.clone()}else{
            tx.query_row("SELECT value FROM app_settings WHERE key=?1",[subject_key(target)],|r|r.get::<_,String>(0)).optional().map_err(|e|e.to_string())?.unwrap_or_default()
        };
        let mut write=FloatingLocalWrite{id:previous.as_ref().map_or(0,|v|v.id),target:target.into(),subject,local_id:id,base,desired:desired.clone(),cloud_id:previous.as_ref().or(in_flight.as_ref()).and_then(|v|v.cloud_id.clone())};
        replace_local_task(&tx,&desired,"feishu-local")?;
        if write.id==0 {
            tx.execute("INSERT INTO floating_local_writes(target,subject,local_id,state,body,created_at) VALUES(?1,?2,?3,'queued','',?4)",params![target,write.subject,write.local_id,now()]).map_err(|e|e.to_string())?;
            write.id=tx.last_insert_rowid();
        }
        tx.execute("UPDATE floating_local_writes SET body=?1 WHERE id=?2 AND state='queued'",params![serde_json::to_string(&write).map_err(|e|e.to_string())?,write.id]).map_err(|e|e.to_string())?;
        tx.commit().map_err(|e|e.to_string())?;
        Ok(write)
    }
    pub(crate) fn floating_local_queued(&self,target:&str)->Result<Vec<FloatingLocalWrite>,String>{
        let mut q=self.connection.prepare("SELECT body FROM floating_local_writes WHERE target=?1 AND state='queued' ORDER BY id LIMIT 20").map_err(|e|e.to_string())?;
        let rows=q.query_map([target],|r|r.get::<_,String>(0)).map_err(|e|e.to_string())?.map(|v|serde_json::from_str(&v.map_err(|e|e.to_string())?).map_err(|e|e.to_string())).collect();
        rows
    }
    pub(crate) fn floating_local_attention(&self,target:&str)->Result<i64,String>{
        self.connection.query_row("SELECT count(*) FROM floating_local_writes WHERE target=?1 AND state IN ('uncertain','conflict','blocked')",[target],|r|r.get(0)).map_err(|e|e.to_string())
    }
    pub(crate) fn floating_local_status(&self,target:&str)->Result<FloatingOutboxStatus,String>{
        let pending=self.connection.query_row("SELECT count(*) FROM floating_local_writes WHERE target=?1 AND state='queued'",[target],|r|r.get(0)).map_err(|e|e.to_string())?;
        Ok(FloatingOutboxStatus{pending,attention:self.floating_local_attention(target)?})
    }
    pub(crate) fn floating_local_mark(&self,id:i64,state:&str,cloud_id:Option<&str>,expected:Option<&FloatingLocalWrite>)->Result<(),String>{
        if !["queued","uncertain","conflict","blocked"].contains(&state){return Err("写入状态无效".into());}
        let (mut write,old)=load(&self.connection,id)?;
        if let Some(expected)=expected {
            if serde_json::to_value(&write).map_err(|e|e.to_string())?!=serde_json::to_value(expected).map_err(|e|e.to_string())? {return Err("本地任务在后台准备期间已变化，已跳过旧版本".into());}
        }
        if !["queued","uncertain"].contains(&old.as_str()){return Err("写入状态已变化".into());}
        if let Some(cloud_id)=cloud_id {write.cloud_id=Some(cloud_id.into());}
        self.connection.execute("UPDATE floating_local_writes SET state=?1,body=?2,cloud_id=?3 WHERE id=?4 AND state=?5",params![state,serde_json::to_string(&write).map_err(|e|e.to_string())?,write.cloud_id,id,old]).map_err(|e|e.to_string())?;
        Ok(())
    }
    pub(crate) fn floating_local_bind_subject(&self,id:i64,subject:&str)->Result<(),String>{
        if subject.is_empty(){return Err("飞书用户身份未核实".into());}
        let (mut write,state)=load(&self.connection,id)?;
        if state!="queued"||(!write.subject.is_empty()&&write.subject!=subject){return Err("待上传任务所属飞书账号已变化".into());}
        write.subject=subject.into();
        self.connection.execute("UPDATE floating_local_writes SET subject=?1,body=?2 WHERE id=?3 AND state='queued'",params![subject,serde_json::to_string(&write).map_err(|e|e.to_string())?,id]).map_err(|e|e.to_string())?;
        Ok(())
    }
    pub(crate) fn floating_local_uncertain(&self,target:&str)->Result<Vec<FloatingLocalWrite>,String>{
        let mut q=self.connection.prepare("SELECT body FROM floating_local_writes WHERE target=?1 AND state='uncertain' ORDER BY id").map_err(|e|e.to_string())?;
        let rows=q.query_map([target],|r|r.get::<_,String>(0)).map_err(|e|e.to_string())?.map(|v|serde_json::from_str(&v.map_err(|e|e.to_string())?).map_err(|e|e.to_string())).collect();
        rows
    }
    pub(crate) fn complete_floating_local(&mut self,id:i64,remote:&Task)->Result<(),String>{
        let tx=self.connection.transaction().map_err(|e|e.to_string())?;
        let (write,state)=load(&tx,id)?;
        if state!="uncertain"||remote.id!=write.cloud_id.as_deref().unwrap_or_else(||write.base.as_ref().map_or("",|t|t.id.as_str())) {return Err("飞书读回与本地写入日志不一致".into());}
        let mut queued=Vec::new();
        {
            let mut query=tx.prepare("SELECT id,body FROM floating_local_writes WHERE target=?1 AND local_id=?2 AND state='queued' ORDER BY id").map_err(|e|e.to_string())?;
            let rows=query.query_map(params![write.target,write.local_id],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?))).map_err(|e|e.to_string())?;
            for row in rows {let (next_id,body)=row.map_err(|e|e.to_string())?;queued.push((next_id,serde_json::from_str::<FloatingLocalWrite>(&body).map_err(|e|e.to_string())?));}
        }
        if queued.is_empty() {
            if write.local_id!=remote.id {remove_local_task(&tx,&write.local_id)?;}
            replace_local_task(&tx,remote,"feishu")?;
        }else{
            let latest=tx.query_row("SELECT id,title,detail,progress,quadrant,status,today,planned_date,updated_at FROM tasks WHERE id=?1",[&write.local_id],row_to_task).map_err(|e|e.to_string())?;
            if write.local_id!=remote.id {remove_local_task(&tx,&write.local_id)?;}
            let mut latest=latest;latest.id=remote.id.clone();
            replace_local_task(&tx,&latest,"feishu-local")?;
            for (next_id,mut next) in queued {
                next.local_id=remote.id.clone();next.base=Some(remote.clone());next.cloud_id=Some(remote.id.clone());next.desired.id=remote.id.clone();
                tx.execute("UPDATE floating_local_writes SET local_id=?1,body=?2,cloud_id=?3 WHERE id=?4 AND state='queued'",params![remote.id,serde_json::to_string(&next).map_err(|e|e.to_string())?,remote.id,next_id]).map_err(|e|e.to_string())?;
            }
        }
        tx.execute("UPDATE floating_local_writes SET state='completed' WHERE id=?1 AND state='uncertain'",[id]).map_err(|e|e.to_string())?;
        tx.commit().map_err(|e|e.to_string())?;
        Ok(())
    }
    pub(crate) fn undo_floating_queued(&mut self,id:i64,target:&str)->Result<UndoResult,String>{
        let tx=self.connection.transaction().map_err(|e|e.to_string())?;
        let (write,state)=load(&tx,id)?;
        if write.target!=target {return Err("飞书连接已变化，旧撤销入口失效".into());}
        if state!="queued" {return Err("任务已进入飞书提交或核实阶段，请在本地工作台修改；不会直接重发或删除云端记录".into());}
        let earlier_in_flight:i64=tx.query_row("SELECT EXISTS(SELECT 1 FROM floating_local_writes WHERE target=?1 AND local_id=?2 AND state='uncertain')",params![target,write.local_id],|r|r.get(0)).map_err(|e|e.to_string())?;
        if let Some(base)=&write.base {replace_local_task(&tx,base,if earlier_in_flight!=0{"feishu-local"}else{"feishu"})?;}else{remove_local_task(&tx,&write.local_id)?;}
        tx.execute("UPDATE floating_local_writes SET state='cancelled' WHERE id=?1 AND state='queued'",[id]).map_err(|e|e.to_string())?;
        tx.commit().map_err(|e|e.to_string())?;
        Ok(UndoResult{undone:true,task_title:Some(write.desired.title)})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn task()->Task{Task{id:"recA".into(),title:"通用任务".into(),detail:"资料整理".into(),progress:20,quadrant:"in".into(),status:"进行中".into(),today:false,planned_date:None,updated_at:100}}
    fn input(id:Option<String>,progress:u8,expected:Option<&Task>)->ConfirmInput{
        ConfirmInput{task_id:id,temporary_title:Some("新任务".into()),description:"示例详情".into(),progress,quadrant:Some("in".into()),today:false,change_planned_date:false,planned_date:None,expected_title:expected.map(|v|v.title.clone()),expected_progress:expected.map(|v|v.progress),expected_status:expected.map(|v|v.status.clone()),expected_planned_date_known:expected.is_some(),expected_planned_date:expected.and_then(|v|v.planned_date.clone())}
    }
    #[test]
    fn floating_edits_commit_locally_and_coalesce_before_cloud_send(){
        let mut s=Storage::open(":memory:".into()).unwrap();s.set_setting("task_source.active","feishu").unwrap();s.replace_remote_tasks(&[task()],"feishu").unwrap();
        let first=s.enqueue_floating_local(&input(Some("recA".into()),40,Some(&task())),"target").unwrap();
        assert_eq!(s.list_tasks().unwrap()[0].progress,40);
        s.replace_remote_tasks(&[task()],"feishu").unwrap();
        let local=s.list_tasks().unwrap().remove(0);assert_eq!(local.progress,40,"cloud refresh must preserve pending local edit");
        let second=s.enqueue_floating_local(&input(Some("recA".into()),60,Some(&local)),"target").unwrap();
        assert_eq!(second.id,first.id);assert_eq!(second.base.unwrap().progress,20);
        assert_eq!(s.floating_local_queued("target").unwrap()[0].desired.progress,60);
        assert!(s.undo_floating_queued(first.id,"target").unwrap().undone);
        assert_eq!(s.list_tasks().unwrap()[0].progress,20);
    }
    #[test]
    fn in_flight_create_keeps_a_later_local_edit_and_rebases_it_on_cloud_id(){
        let mut s=Storage::open(":memory:".into()).unwrap();s.set_setting("task_source.active","feishu").unwrap();s.replace_remote_tasks(&[],"feishu").unwrap();
        let first=s.enqueue_floating_local(&input(None,10,None),"target").unwrap();
        s.floating_local_mark(first.id,"uncertain",None,Some(&first)).unwrap();
        let later=s.enqueue_floating_local(&input(Some(first.local_id.clone()),50,Some(&first.desired)),"target").unwrap();
        assert_ne!(later.id,first.id);
        s.floating_local_mark(first.id,"uncertain",Some("recNew"),None).unwrap();
        let mut remote=first.desired.clone();remote.id="recNew".into();
        s.complete_floating_local(first.id,&remote).unwrap();
        let pending=s.floating_local_queued("target").unwrap();
        assert_eq!(pending.len(),1);assert_eq!(pending[0].local_id,"recNew");
        assert_eq!(pending[0].base.as_ref().unwrap().progress,10);
        assert_eq!(pending[0].desired.progress,50);
        let local=s.list_tasks().unwrap().remove(0);assert_eq!(local.id,"recNew");assert_eq!(local.progress,50);
    }
    #[test]
    fn undo_later_edit_keeps_earlier_in_flight_local_create_visible(){
        let mut s=Storage::open(":memory:".into()).unwrap();s.set_setting("task_source.active","feishu").unwrap();s.replace_remote_tasks(&[],"feishu").unwrap();
        let first=s.enqueue_floating_local(&input(None,10,None),"target").unwrap();
        s.floating_local_mark(first.id,"uncertain",None,Some(&first)).unwrap();
        let later=s.enqueue_floating_local(&input(Some(first.local_id.clone()),50,Some(&first.desired)),"target").unwrap();
        assert!(s.undo_floating_queued(later.id,"target").unwrap().undone);
        s.replace_remote_tasks(&[],"feishu").unwrap();
        let current=s.list_tasks().unwrap();
        assert_eq!(current.len(),1);
        assert_eq!(current[0].id,first.local_id);
        assert_eq!(current[0].progress,10);
    }
}
