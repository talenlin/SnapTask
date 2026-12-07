//! Local CLI for completion notes. Uses the same Windows credential as SnapTask.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{self, Read},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

const IDENTIFIER: &str = "app.snaptask.desktop";
const CREDENTIAL_SERVICE: &str = "app.snaptask.desktop.ime-api";
const CREDENTIAL_USER_PREFIX: &str = "local-input-method:";
const MAX_BODY_BYTES: usize = 4096;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Discovery {
    api_version: u8,
    port: u16,
    pid: u32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Completion<'a> {
    source: &'a str,
    title: &'a str,
    summary: &'a str,
    external_task_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_id: Option<&'a str>,
}

#[derive(Debug, PartialEq)]
enum Action {
    Help,
    Status,
    Complete(Options),
}

#[derive(Debug, Default, PartialEq)]
struct Options {
    source: String,
    event_id: String,
    title: String,
    summary: Option<String>,
    summary_file: Option<PathBuf>,
    summary_stdin: bool,
    task_id: Option<String>,
}

fn help() -> &'static str {
    "SnapTask local CLI\n\
Usage:\n\
  snaptask-cli status\n\
  snaptask-cli complete --source codex --event-id <stable-id> --title <title> --summary <text>\n\
  snaptask-cli complete --source dsh --event-id <stable-id> --title <title> --summary-file <utf8-file> [--task-id <id>]\n\
  snaptask-cli complete --source codex --event-id <stable-id> --title <title> --summary-stdin\n\
The app must be running with its local API enabled. The token is read from Windows Credential Manager.\n\
Never pass the token as an argument or include it in a prompt.\n"
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Action, String> {
    let mut args = args.into_iter();
    match args.next().as_deref() {
        None | Some("help" | "--help" | "-h") => return Ok(Action::Help),
        Some("status") => {
            if args.next().is_some() {
                return Err("status 不接受参数".into());
            }
            return Ok(Action::Status);
        }
        Some("complete") => (),
        _ => return Err("未知命令；请运行 snaptask-cli --help".into()),
    }
    let mut out = Options::default();
    while let Some(flag) = args.next() {
        if flag == "--summary-stdin" {
            if out.summary_stdin {
                return Err("--summary-stdin 重复".into());
            }
            out.summary_stdin = true;
            continue;
        }
        let value = args.next().ok_or_else(|| format!("{flag} 缺少值"))?;
        match flag.as_str() {
            "--source" if out.source.is_empty() => out.source = value,
            "--event-id" if out.event_id.is_empty() => out.event_id = value,
            "--title" if out.title.is_empty() => out.title = value,
            "--summary" if out.summary.is_none() => out.summary = Some(value),
            "--summary-file" if out.summary_file.is_none() => {
                out.summary_file = Some(PathBuf::from(value))
            }
            "--task-id" if out.task_id.is_none() => out.task_id = Some(value),
            _ => return Err(format!("无效或重复的参数：{flag}")),
        }
    }
    if out.source.is_empty() || out.event_id.is_empty() || out.title.trim().is_empty() {
        return Err("complete 必须提供 --source、--event-id 和 --title".into());
    }
    if out.source.len() > 32
        || !out
            .source
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("--source 仅可使用 1–32 位英文字母、数字、- 或 _".into());
    }
    if out.event_id.len() > 256 || out.title.chars().count() > 200 {
        return Err("任务编号或标题过长".into());
    }
    if out.summary.is_some() as u8 + out.summary_file.is_some() as u8 + out.summary_stdin as u8 != 1
    {
        return Err("请在 --summary、--summary-file、--summary-stdin 中恰选一种".into());
    }
    Ok(Action::Complete(out))
}

fn discovery_path() -> Result<PathBuf, String> {
    let home = env::var_os("APPDATA").ok_or("未找到当前 Windows 用户的 APPDATA 目录")?;
    Ok(PathBuf::from(home).join(IDENTIFIER).join("ime-api.json"))
}

fn read_discovery(path: &PathBuf) -> Result<Discovery, String> {
    let bytes =
        fs::read(path).map_err(|_| "SnapTask 本机 API 未开启或应用未运行；请在工作台设置中开启")?;
    let value: Discovery =
        serde_json::from_slice(&bytes).map_err(|_| "SnapTask 本机地址文件格式无效")?;
    if value.api_version != 1 || value.port == 0 || value.pid == 0 {
        return Err("SnapTask 本机地址文件格式无效".into());
    }
    Ok(value)
}

#[cfg(windows)]
fn load_token() -> Result<String, String> {
    keyring::Entry::new(
        CREDENTIAL_SERVICE,
        &format!("{CREDENTIAL_USER_PREFIX}{IDENTIFIER}"),
    )
    .and_then(|entry| entry.get_password())
    .map_err(|_| "未找到 SnapTask 本机 API 令牌；请在工作台设置中开启接口".into())
}
#[cfg(not(windows))]
fn load_token() -> Result<String, String> {
    Err("目前只支持 Windows".into())
}

fn client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|_| "无法创建本机请求".into())
}

fn request_error(status: reqwest::StatusCode, response: reqwest::blocking::Response) -> String {
    let code = response
        .json::<Value>()
        .ok()
        .and_then(|v| v.get("code").and_then(Value::as_str).map(str::to_owned));
    match status.as_u16() {
        400 => format!(
            "请求被拒绝：{}",
            code.as_deref().unwrap_or("invalid_request")
        ),
        401 => "本机 API 令牌失效；请在工作台重新生成令牌后重试".into(),
        409 => "同一任务编号已提交不同内容；请核对原纪要或改用新的任务编号".into(),
        429 => "提交过于频繁；稍后用相同编号重试".into(),
        _ => format!(
            "SnapTask 未确认写入（HTTP {}）；请用相同编号核对或重试",
            status.as_u16()
        ),
    }
}

fn event_hash(source: &str, event_id: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(format!("{source}\n{event_id}").as_bytes())
    )
}

fn read_summary(options: &Options) -> Result<String, String> {
    let text = if let Some(value) = &options.summary {
        value.clone()
    } else if let Some(path) = &options.summary_file {
        fs::read_to_string(path).map_err(|_| "无法读取 UTF-8 纪要文件".to_string())?
    } else {
        let mut value = String::new();
        io::stdin()
            .take(4097)
            .read_to_string(&mut value)
            .map_err(|_| "无法从标准输入读取纪要".to_string())?;
        value
    };
    let text = text.trim().to_owned();
    if text.is_empty() || text.chars().count() > 3000 {
        return Err("纪要须为 1–3000 个字符".into());
    }
    Ok(text)
}

fn post_completion(port: u16, token: &str, hash: &str, body: Vec<u8>) -> Result<Value, String> {
    let response = client()?
        .post(format!("http://127.0.0.1:{port}/v1/agent-completions"))
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .header("Idempotency-Key", format!("agt_{hash}"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .map_err(|_| {
            "未收到 SnapTask 确认；请保持相同任务编号和内容，检查应用状态后重试".to_string()
        })?;
    let status = response.status();
    if !status.is_success() {
        return Err(request_error(status, response));
    }
    let result: Value = response
        .json()
        .map_err(|_| "响应无法解析；请保持相同任务编号和内容，核对本地任务".to_string())?;
    if result.get("status").and_then(Value::as_str) != Some("recorded")
        || result.pointer("/task/id").and_then(Value::as_str).is_none()
    {
        return Err("响应未确认完成纪要；请核对本地任务".into());
    }
    Ok(result)
}

fn complete(options: Options) -> Result<(), String> {
    let summary = read_summary(&options)?;
    let hash = event_hash(&options.source, &options.event_id);
    let body = serde_json::to_vec(&Completion {
        source: &options.source,
        title: options.title.trim(),
        summary: &summary,
        external_task_id: &hash,
        task_id: options.task_id.as_deref(),
    })
    .map_err(|_| "无法生成请求内容")?;
    if body.len() > MAX_BODY_BYTES {
        return Err("纪要请求超过 4096 字节，请精简后再提交".into());
    }
    let endpoint = read_discovery(&discovery_path()?)?;
    let token = load_token()?;
    let result = post_completion(endpoint.port, &token, &hash, body)?;
    println!("{}", result);
    Ok(())
}

fn status() -> Result<(), String> {
    let endpoint = read_discovery(&discovery_path()?)?;
    let token = load_token()?;
    let response = client()?
        .get(format!(
            "http://127.0.0.1:{}/v1/operations/cli-status-probe",
            endpoint.port
        ))
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .send()
        .map_err(|_| "无法连接 SnapTask 本机 API；请确认应用正在运行".to_string())?;
    match response.status().as_u16() {
        404 => {
            println!(
                "SnapTask 本机 API 已就绪；端口 {}，令牌有效。",
                endpoint.port
            );
            Ok(())
        }
        401 => Err("本机 API 令牌失效；请在工作台重新生成令牌".into()),
        _ => Err("SnapTask 本机 API 状态未核实".into()),
    }
}

fn run() -> Result<(), String> {
    match parse_args(env::args().skip(1))? {
        Action::Help => {
            print!("{}", help());
            Ok(())
        }
        Action::Status => status(),
        Action::Complete(options) => complete(options),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("SnapTask CLI：{message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
    };

    #[test]
    fn parse_requires_stable_event_and_one_summary_source() {
        assert!(parse_args(
            [
                "complete",
                "--source",
                "codex",
                "--event-id",
                "run-1",
                "--title",
                "验收",
                "--summary",
                "完成"
            ]
            .map(str::to_owned)
        )
        .is_ok());
        assert!(parse_args(
            [
                "complete",
                "--source",
                "codex",
                "--title",
                "验收",
                "--summary",
                "完成"
            ]
            .map(str::to_owned)
        )
        .is_err());
        assert!(parse_args(
            [
                "complete",
                "--source",
                "codex",
                "--event-id",
                "run-1",
                "--title",
                "验收",
                "--summary",
                "完成",
                "--summary-stdin"
            ]
            .map(str::to_owned)
        )
        .is_err());
    }

    #[test]
    fn idempotency_key_is_stable_and_scoped_by_source() {
        assert_eq!(event_hash("codex", "run-1"), event_hash("codex", "run-1"));
        assert_ne!(event_hash("codex", "run-1"), event_hash("dsh", "run-1"));
        assert_eq!(event_hash("codex", "run-1").len(), 64);
    }

    #[test]
    fn body_uses_same_hash_for_external_task_id() {
        let hash = event_hash("codex", "run-1");
        let body = serde_json::to_value(Completion {
            source: "codex",
            title: "通用任务",
            summary: "完成。",
            external_task_id: &hash,
            task_id: None,
        })
        .unwrap();
        assert_eq!(body["externalTaskId"], hash);
        assert!(body.get("taskId").is_none());
    }

    #[test]
    fn posts_authenticated_completion_to_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let worker = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut start = String::new();
            reader.read_line(&mut start).unwrap();
            assert_eq!(start.trim_end(), "POST /v1/agent-completions HTTP/1.1");
            let mut authorization = String::new();
            let mut key = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                let (name, value) = line.trim_end().split_once(':').unwrap();
                match name.to_ascii_lowercase().as_str() {
                    "authorization" => authorization = value.trim().into(),
                    "idempotency-key" => key = value.trim().into(),
                    "content-length" => length = value.trim().parse::<usize>().unwrap(),
                    _ => (),
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            assert_eq!(authorization, "Bearer test-token");
            assert_eq!(key, "agt_abcdef");
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap()["summary"],
                "完成本地验收"
            );
            let response = r#"{"status":"recorded","task":{"id":"task-1"}}"#;
            let stream = reader.get_mut();
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",response.len()).unwrap();
        });
        let body = serde_json::to_vec(
            &serde_json::json!({"source":"codex","title":"验收","summary":"完成本地验收"}),
        )
        .unwrap();
        let result = post_completion(port, "test-token", "abcdef", body).unwrap();
        assert_eq!(result["task"]["id"], "task-1");
        worker.join().unwrap();
    }
}
