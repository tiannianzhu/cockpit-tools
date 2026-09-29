use super::*;
include!("codex_official_app_server_isolated_tests.rs");

#[test]
fn metadata_rebuild_uses_one_list_request_even_when_more_threads_exist() {
    request_thread_metadata_rebuild(|method, params| {
        assert_eq!(method, "thread/list");
        assert_eq!(params["limit"], 1);
        assert!(params["cursor"].is_null());
        assert!(params["modelProviders"].is_null());
        assert_eq!(params["sourceKinds"], json!([]));
        assert_eq!(params["archived"], false);
        Ok(json!({"data": [{"id": "first"}], "nextCursor": "second"}))
    })
    .unwrap();
}

fn assign_projects_with_responses(
    stdin: &mut impl Write,
    receiver: &mpsc::Receiver<String>,
    mapped_threads: &[(String, String)],
) -> Result<(), String> {
    let mut request_id = 3;
    assign_imported_threads_to_projects(mapped_threads, |method, params, deadline| {
        let id = request_id;
        request_id += 1;
        send_request(stdin, json!({"method": method, "id": id, "params": params}))
            .map_err(AppServerWaitFailure::Response)?;
        let response = wait_for_response_value_until(receiver, id, deadline)?;
        Ok(response["result"].clone())
    })
}

#[test]
fn imported_project_binding_rejects_repeated_pagination_cursor() {
    let (sender, receiver) = mpsc::channel();
    for id in [3, 4] {
        sender
            .send(json!({"id":id,"result":{"data":[],"nextCursor":"repeat"}}).to_string())
            .unwrap();
    }
    let mut stdin = Vec::new();
    assert!(assign_projects_with_responses(
        &mut stdin,
        &receiver,
        &[("thread".into(), "/new/project".into())]
    )
    .unwrap_err()
    .contains("分页异常"));
    assert_eq!(String::from_utf8(stdin).unwrap().lines().count(), 2);
}

#[test]
fn unrelated_notifications_do_not_extend_the_response_deadline() {
    let (sender, receiver) = mpsc::channel();
    for _ in 0..100 {
        sender
            .send(json!({"method":"notification"}).to_string())
            .unwrap();
    }
    let error =
        wait_for_response_value_until(&receiver, 3, Instant::now() + Duration::from_millis(10))
            .err()
            .unwrap();
    assert!(error.is_timeout());
}

#[test]
fn imported_project_binding_paginates_and_updates_matching_project() {
    let (sender, receiver) = mpsc::channel();
    sender
        .send(json!({"id":3,"result":{"data":[],"nextCursor":"page-2"}}).to_string())
        .unwrap();
    sender.send(json!({"id":4,"result":{"data":[{"id":"destination","roots":[{"path":"/b/project"}]}],"nextCursor":null}}).to_string()).unwrap();
    sender
        .send(json!({"id":5,"result":{}}).to_string())
        .unwrap();
    let mut stdin = Vec::new();
    assign_projects_with_responses(
        &mut stdin,
        &receiver,
        &[("thread-1".into(), "/b/project".into())],
    )
    .unwrap();
    let requests = String::from_utf8(stdin)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<JsonValue>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(requests[1]["params"]["cursor"], "page-2");
    assert_eq!(requests[2]["method"], "thread/metadata/update");
    assert_eq!(requests[2]["params"]["projectId"], "destination");
    assert_eq!(requests[2]["params"]["threadId"], "thread-1");
}

#[test]
fn older_servers_without_project_api_keep_cwd_fallback() {
    let (sender, receiver) = mpsc::channel();
    sender
        .send(
            json!({"id":3,"error":{"code":-32600,"message":"unknown variant `project/list`"}})
                .to_string(),
        )
        .unwrap();
    let mut stdin = Vec::new();
    assign_projects_with_responses(
        &mut stdin,
        &receiver,
        &[("thread-1".into(), "/b/project".into())],
    )
    .unwrap();
    assert_eq!(String::from_utf8(stdin).unwrap().lines().count(), 1);
}

#[test]
fn unmatched_project_returns_warning_without_assigning_arbitrary_project() {
    let (sender, receiver) = mpsc::channel();
    sender.send(json!({"id":3,"result":{"data":[{"id":"other","roots":[{"path":"/other"}]}],"nextCursor":null}}).to_string()).unwrap();
    let mut stdin = Vec::new();
    let result = assign_projects_with_responses(
        &mut stdin,
        &receiver,
        &[("thread-1".into(), "/b/project".into())],
    );
    assert!(result
        .unwrap_err()
        .contains("未找到目标目录对应的 Codex 项目"));
    assert_eq!(String::from_utf8(stdin).unwrap().lines().count(), 1);
}

#[cfg(unix)]
struct SocketHome(PathBuf);

#[cfg(unix)]
impl SocketHome {
    fn new() -> Self {
        // Keep the control socket path below macOS's Unix socket limit.
        let home = PathBuf::from("/tmp").join(format!("ctws-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(home.join("app-server-control")).unwrap();
        Self(home)
    }

    fn socket_path(&self) -> PathBuf {
        self.0.join("app-server-control/app-server-control.sock")
    }
}

#[cfg(unix)]
impl Drop for SocketHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
#[test]
fn shared_deletion_uses_the_existing_service_and_continues_after_rejection() {
    use std::os::unix::net::UnixListener;
    let home = SocketHome::new();
    let listener = UnixListener::bind(home.socket_path()).unwrap();
    let peer_home = std::fs::canonicalize(&home.0).unwrap();
    let service = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut socket = tungstenite::accept_hdr(
            stream,
            |request: &tungstenite::handshake::server::Request, response| {
                assert_eq!(request.uri().path(), "/rpc");
                Ok(response)
            },
        )
        .unwrap();
        let initialize: JsonValue =
            serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(initialize["method"], "initialize");
        assert_eq!(
            initialize["params"]["capabilities"]["experimentalApi"],
            true
        );
        socket
            .send(Message::Text(
                json!({"id": initialize["id"], "result": {"codexHome": peer_home}})
                    .to_string()
                    .into(),
            ))
            .unwrap();
        let initialized: JsonValue =
            serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(initialized["method"], "initialized");

        for (thread_id, rejected) in [("blocked", true), ("idle", false)] {
            let request: JsonValue =
                serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(request["method"], "thread/delete");
            assert_eq!(request["params"]["threadId"], thread_id);
            let response = if rejected {
                json!({"id": request["id"], "error": {"message": "delete rejected"}})
            } else {
                // Notifications must not be mistaken for the RPC response.
                socket
                    .send(Message::Text(
                        json!({"method": "thread/deleted", "params": {"threadId": thread_id}})
                            .to_string()
                            .into(),
                    ))
                    .unwrap();
                json!({"id": request["id"], "result": {}})
            };
            socket
                .send(Message::Text(response.to_string().into()))
                .unwrap();
        }
        assert!(matches!(socket.read().unwrap(), Message::Close(_)));
        // Dropping the Cockpit client leaves the official service available.
        let (next, _) = listener.accept().unwrap();
        drop(next);
    });
    let result = delete_threads(&home.0, &["blocked".into(), "idle".into()]).unwrap();
    assert_eq!(result.deleted, ["idle"]);
    assert_eq!(result.failures.len(), 1);
    assert!(result.failures[0].contains("delete rejected"));
    drop(UnixStream::connect(home.socket_path()).unwrap());
    service.join().unwrap();
}

#[cfg(unix)]
#[test]
fn shared_deletion_rejects_wrong_codex_home_without_sending_delete() {
    use std::os::unix::net::UnixListener;
    let home = SocketHome::new();
    let wrong_home = SocketHome::new();
    let listener = UnixListener::bind(home.socket_path()).unwrap();
    let service = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut socket = tungstenite::accept(stream).unwrap();
        let initialize: JsonValue =
            serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(initialize["method"], "initialize");
        socket
            .send(Message::Text(
                json!({"id": initialize["id"], "result": {"codexHome": wrong_home.0}})
                    .to_string()
                    .into(),
            ))
            .unwrap();
        assert!(matches!(socket.read().unwrap(), Message::Close(_)));
    });
    let error = delete_threads(&home.0, &["thread".into()]).err().unwrap();
    assert!(error.contains("目录不匹配"), "{error}");
    service.join().unwrap();
}

#[cfg(unix)]
#[test]
fn only_absent_or_refused_shared_sockets_allow_a_temporary_service() {
    use std::os::unix::net::{UnixDatagram, UnixListener};
    let home = SocketHome::new();
    assert!(connect_shared_app_server(&home.0).unwrap().is_none());
    let listener = UnixListener::bind(home.socket_path()).unwrap();
    drop(listener);
    assert!(connect_shared_app_server(&home.0).unwrap().is_none());
    // A stale socket is left for Codex to manage, not removed by Cockpit.
    assert!(home.socket_path().exists());
    std::fs::remove_file(home.socket_path()).unwrap();
    // A mismatched socket type fails consistently on macOS and Linux.
    let _datagram = UnixDatagram::bind(home.socket_path()).unwrap();
    assert!(connect_shared_app_server(&home.0).is_err());
}

#[cfg(unix)]
#[test]
fn shared_handshake_failure_does_not_start_a_temporary_service() {
    use std::io::Read;
    use std::os::unix::net::UnixListener;
    let home = SocketHome::new();
    let listener = UnixListener::bind(home.socket_path()).unwrap();
    let service = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut buffer = [0; 4096];
        stream.read(&mut buffer).unwrap();
        stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
    });
    let error = match AppServerSession::for_deletion(&home.0) {
        Err(error) => error,
        Ok(_) => panic!("failed handshake must not start a different service"),
    };
    assert!(error.contains("WebSocket 握手失败"), "{error}");
    service.join().unwrap();
}

#[test]
fn deletion_continues_after_a_rejected_thread() {
    let mut visited = Vec::new();
    let result = delete_threads_with(&["first".into(), "blocked".into(), "last".into()], |id| {
        visited.push(id.to_string());
        if id == "blocked" {
            Err("forked history still references it".into())
        } else {
            Ok(())
        }
    });
    assert_eq!(visited, ["first", "blocked", "last"]);
    assert_eq!(result.deleted, ["first", "last"]);
    assert_eq!(
        result.failures,
        ["blocked: forked history still references it"]
    );
}

#[test]
fn macos_candidates_prefer_embedded_cli_and_keep_legacy_fallback() {
    for launch in [
        "/fixture/ChatGPT.app",
        "/fixture/ChatGPT.app/Contents/MacOS/ChatGPT",
        "/fixture/ChatGPT.app/Contents/Resources/codex",
    ] {
        let mut candidates = Vec::new();
        push_candidate_from_codex_launch_path(&mut candidates, Path::new(launch));
        assert_eq!(candidates, vec![
            PathBuf::from("/fixture/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex"),
            PathBuf::from("/fixture/ChatGPT.app/Contents/Resources/codex"),
        ]);
    }
}

#[test]
fn keeps_direct_embedded_cli_path() {
    let path = PathBuf::from(
        "/fixture/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex",
    );
    let mut candidates = Vec::new();
    push_candidate_from_codex_launch_path(&mut candidates, &path);
    push_candidate_from_codex_launch_path(&mut candidates, &path);
    assert_eq!(candidates, vec![path]);
}

#[test]
fn prioritizes_nested_macos_cli_and_preserves_legacy_fallback() {
    for root in ["/Applications/ChatGPT.app", "/Volumes/Apps Disk/Codex.app"] {
        for launch in [
            PathBuf::from(root),
            PathBuf::from(root).join("Contents/MacOS/ChatGPT"),
        ] {
            let mut candidates = Vec::new();
            push_candidate_from_codex_launch_path(&mut candidates, &launch);
            assert_eq!(
                candidates,
                vec![
                    PathBuf::from(root)
                        .join("Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex"),
                    PathBuf::from(root).join("Contents/Resources/codex"),
                ]
            );
        }
    }
}

#[test]
fn preserves_direct_nested_macos_cli_executable() {
    let path = PathBuf::from(
        "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex",
    );
    let mut candidates = Vec::new();
    push_candidate_from_codex_launch_path(&mut candidates, &path);
    assert_eq!(candidates, vec![path]);
}

#[test]
fn maps_macos_launch_binary_to_resources_app_server() {
    let launch_path = PathBuf::from("/Applications/Codex.app/Contents/MacOS/Codex");
    let app_server_path = app_server_executable_from_codex_launch_path(&launch_path)
        .expect("resolve app-server path");

    assert_eq!(
        app_server_path,
        PathBuf::from("/Applications/Codex.app/Contents/Resources/codex")
    );
}

#[test]
fn maps_chatgpt_macos_launch_binary_to_resources_app_server() {
    let launch_path = PathBuf::from("/Applications/ChatGPT.app/Contents/MacOS/ChatGPT");
    let app_server_path = app_server_executable_from_codex_launch_path(&launch_path)
        .expect("resolve app-server path");

    assert_eq!(
        app_server_path,
        PathBuf::from("/Applications/ChatGPT.app/Contents/Resources/codex")
    );
}

#[test]
fn maps_macos_app_root_to_resources_app_server() {
    let launch_path = PathBuf::from("/Applications/Codex.app");
    let app_server_path = app_server_executable_from_codex_launch_path(&launch_path)
        .expect("resolve app-server path");

    assert_eq!(
        app_server_path,
        PathBuf::from("/Applications/Codex.app/Contents/Resources/codex")
    );
}

#[test]
fn maps_chatgpt_macos_app_root_to_resources_app_server() {
    let launch_path = PathBuf::from("/Applications/ChatGPT.app");
    let app_server_path = app_server_executable_from_codex_launch_path(&launch_path)
        .expect("resolve app-server path");

    assert_eq!(
        app_server_path,
        PathBuf::from("/Applications/ChatGPT.app/Contents/Resources/codex")
    );
}

#[test]
fn maps_windows_launch_binary_to_resources_app_server() {
    let launch_path =
        PathBuf::from("C:/Program Files/WindowsApps/OpenAI.Codex_1.2.3/app/Codex.exe");
    let app_server_path = app_server_executable_from_codex_launch_path(&launch_path)
        .expect("resolve app-server path");

    assert_eq!(
        app_server_path,
        PathBuf::from("C:/Program Files/WindowsApps/OpenAI.Codex_1.2.3/app/resources/codex.exe")
    );
}

#[test]
fn maps_chatgpt_windows_launch_binary_to_resources_app_server() {
    let launch_path =
        PathBuf::from("C:/Program Files/WindowsApps/OpenAI.ChatGPT_1.2.3/app/ChatGPT.exe");
    let app_server_path = app_server_executable_from_codex_launch_path(&launch_path)
        .expect("resolve app-server path");

    assert_eq!(
        app_server_path,
        PathBuf::from("C:/Program Files/WindowsApps/OpenAI.ChatGPT_1.2.3/app/resources/codex.exe")
    );
}

#[test]
fn keeps_existing_resources_app_server_path() {
    let app_server_path =
        PathBuf::from("C:/Program Files/WindowsApps/OpenAI.Codex_1.2.3/app/resources/codex.exe");

    assert_eq!(
        app_server_executable_from_codex_launch_path(&app_server_path),
        Some(app_server_path)
    );
}

#[test]
fn maps_linux_chatgpt_binary_to_resources_app_server() {
    let launch_path = PathBuf::from("/usr/lib/chatgpt/ChatGPT");
    assert_eq!(
        app_server_executable_from_codex_launch_path(&launch_path),
        Some(PathBuf::from("/usr/lib/chatgpt/resources/codex"))
    );
}
