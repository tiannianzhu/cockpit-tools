//! Read only visible text, never raw session metadata, images or reasoning.
use super::{rollout_reader, session_meta_id};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

const MAX_LINE: u64 = 8 * 1024 * 1024;
const MAX_SCAN: u64 = 256 * 1024 * 1024;
const MAX_OUTPUT: usize = 4 * 1024 * 1024;
const MAX_RECORDS: usize = 10_000;

fn parts(content: &Value, agent: bool) -> Option<Vec<Value>> {
    let parts: Vec<_> = content
        .as_array()?
        .iter()
        .filter_map(|part| {
            let text = part["text"].as_str()?;
            match part["type"].as_str() {
                Some(kind @ ("input_text" | "output_text" | "text")) => {
                    Some(json!({"type":kind,"text":text}))
                }
                None if agent => Some(json!({"text":text})),
                _ => None,
            }
        })
        .collect();
    (!parts.is_empty()).then_some(parts)
}

fn project(record: &Value, details: bool) -> Option<(Value, bool)> {
    let event = record["type"].as_str()?;
    let p = &record["payload"];
    let kind = p["type"].as_str()?;
    let mut detail = false;
    let payload = match (event, kind) {
        ("event_msg", "user_message" | "agent_message") => {
            json!({"type":kind,"message":p["message"].as_str()?})
        }
        ("event_msg", "item_completed") => {
            let item = &p["item"];
            let role = item["type"].as_str()?;
            if !matches!(role, "UserMessage" | "AgentMessage") {
                return None;
            }
            let content = parts(&item["content"], role == "AgentMessage")?;
            json!({"type":kind,"item":{"type":role,"content":content}})
        }
        ("response_item", "message") => {
            let role = p["role"].as_str()?;
            match role {
                "user" | "assistant" => (),
                "developer" | "system" if details => detail = true,
                _ => return None,
            }
            json!({"type":kind,"role":role,"content":parts(&p["content"],false)?})
        }
        (
            "response_item",
            "function_call"
            | "function_call_output"
            | "custom_tool_call"
            | "custom_tool_call_output",
        ) if details => {
            detail = true;
            let mut item = json!({"type":kind});
            for field in ["name", "arguments", "input", "output"] {
                if let Some(value) = p[field].as_str() {
                    item[field] = value.into();
                }
            }
            if let Some(output) = parts(&p["output"], false) {
                item["output"] = Value::Array(output);
            }
            item
        }
        _ => return None,
    };
    Some((json!({"type":event,"payload":payload}), detail))
}

pub(crate) fn read(path: &Path, id: &str, details: bool) -> Result<Value, String> {
    let stream = rollout_reader::open(path).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream).take(MAX_SCAN);
    let mut line = Vec::new();
    let mut records = Vec::new();
    let mut truncated = false;
    let mut verified = false;
    let mut budget = MAX_OUTPUT;
    let mut detail_budget = budget / 2;
    let mut detail_count = 0;
    loop {
        line.clear();
        let len = reader
            .by_ref()
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut line)
            .map_err(|e| e.to_string())?;
        if len == 0 {
            break;
        }
        if len as u64 > MAX_LINE {
            if !line.ends_with(b"\n") {
                reader.skip_until(b'\n').map_err(|e| e.to_string())?;
            }
            truncated = true;
            continue;
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<Value>(&line) else {
            truncated = true;
            continue;
        };
        if !verified {
            if record["type"] != "session_meta" || session_meta_id(&record).as_deref() != Some(id) {
                return Err("会话文件与所选会话不匹配".into());
            }
            verified = true;
            truncated |= !record["payload"]["history_base"].is_null();
            continue;
        }
        let Some((item, detail)) = project(&record, details) else {
            continue;
        };
        if records.len() >= MAX_RECORDS {
            truncated = true;
            break;
        }
        let size = item.to_string().len() + 1;
        if size > budget || (detail && (size > detail_budget || detail_count >= MAX_RECORDS / 2)) {
            truncated = true;
            continue;
        }
        if detail {
            detail_count += 1;
            detail_budget -= size;
        }
        budget -= size;
        records.push(item);
    }
    if !verified {
        return Err("未找到会话元数据".into());
    }
    Ok(json!({"records":records,"truncated":truncated || reader.limit() == 0}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn preview_filters_media_and_private_fields_and_requires_matching_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl.zst");
        let mut input = String::new();
        for row in [
            json!({"type":"session_meta","payload":{"id":"abc","instructions":"private"}}),
            json!({"type":"event_msg","payload":{"type":"user_message","message":"hello","images":["private"]}}),
            json!({"type":"response_item","payload":{"type":"reasoning","encrypted_content":"private"}}),
            json!({"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"instructions"}]}}),
            json!({"type":"response_item","payload":{"type":"function_call","name":"test","arguments":"{}"}}),
            json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"你好"},{"type":"input_image","image_url":"private"}]}}),
            json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"AgentMessage","content":[{"text":"ok"}]}}}),
        ] {
            input.push_str(&format!("{row}\n"));
        }
        let bytes = zstd::stream::encode_all(input.as_bytes(), 0).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert!(read(&path, "other", false).is_err());
        let simple = read(&path, "abc", false).unwrap();
        assert_eq!(simple["truncated"], false);
        assert_eq!(simple["records"].as_array().unwrap().len(), 3);
        assert_eq!(
            simple["records"][1]["payload"]["content"][0]["text"],
            "你好"
        );
        let full = read(&path, "abc", true).unwrap();
        assert_eq!(full["records"].as_array().unwrap().len(), 5);
        assert!(!full.to_string().contains("private"));
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn preview_marks_skipped_lines_and_still_reads_the_next_message() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        use std::io::Write;
        writeln!(
            file,
            r#"{{"type":"session_meta","payload":{{"id":"abc"}}}}"#
        )
        .unwrap();
        file.write_all(&vec![b'x'; MAX_LINE as usize + 1]).unwrap();
        writeln!(file, "\nbroken").unwrap();
        writeln!(
            file,
            r#"{{"type":"event_msg","payload":{{"type":"agent_message","message":"end"}}}}"#
        )
        .unwrap();
        let preview = read(file.path(), "abc", false).unwrap();
        assert_eq!(preview["truncated"], true);
        assert_eq!(preview["records"][0]["payload"]["message"], "end");
    }
}
