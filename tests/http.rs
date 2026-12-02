// Black-box tests exercise the same HTTP endpoints as the console and MCP clients.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Cursor, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::Duration,
};
use tempfile::TempDir;

struct Server {
    child: Child,
    temp: TempDir,
    root: PathBuf,
    url: String,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Server {
    fn start(policy: Value) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        fs::create_dir(&root).unwrap();
        let config = temp.path().join("policy.json");
        fs::write(&config, policy.to_string()).unwrap();
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let child = Command::new(env!("CARGO_BIN_EXE_remote-tools"))
            .env("LOCAL_MCP_DOCKER_SOCKET", temp.path().join("missing.sock"))
            .arg("--root")
            .arg(&root)
            .arg("--config")
            .arg(config)
            .arg("--port")
            .arg(port.to_string())
            .args(["--allowed-host", "mcp.example"])
            .spawn()
            .unwrap();
        let server = Self {
            child,
            temp,
            root,
            url: format!("http://127.0.0.1:{port}"),
        };
        for _ in 0..100 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return server;
            }
            thread::sleep(Duration::from_millis(25));
        }
        panic!("server did not start");
    }
    fn http(
        &self,
        path: &str,
        method: &str,
        headers: &[&str],
        payload: Option<&Value>,
    ) -> (u16, Vec<u8>) {
        let mut cmd = Command::new("curl");
        cmd.args([
            "--noproxy",
            "*",
            "-sS",
            "--max-time",
            "15",
            "--write-out",
            "%{http_code}",
            "-X",
            method,
        ]);
        for h in headers {
            cmd.arg("-H").arg(h);
        }
        if payload.is_some() {
            cmd.args([
                "-H",
                "Content-Type: application/json",
                "--data-binary",
                "@-",
            ]);
        }
        let mut child = cmd
            .arg(format!("{}{path}", self.url))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(json) = payload {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(json.to_string().as_bytes())
                .unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        let mut body = out.stdout;
        let status = body.split_off(body.len() - 3);
        (std::str::from_utf8(&status).unwrap().parse().unwrap(), body)
    }
    fn rpc(&self, method: &str, params: Value) -> Value {
        let (status, body) = self.http(
            "/mcp",
            "POST",
            &["Accept: application/json, text/event-stream"],
            Some(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})),
        );
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let msg: Value = serde_json::from_slice(&body).unwrap();
        assert!(msg.get("error").is_none(), "{msg}");
        msg["result"].clone()
    }
    fn tool(&self, name: &str, arguments: Value) -> Value {
        self.rpc("tools/call", json!({"name":name,"arguments":arguments}))
    }
    fn text(&self, name: &str, args: Value) -> Value {
        let result = self.tool(name, args);
        assert_eq!(result["isError"], false, "{result}");
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }
    fn toggle(&self, name: &str, action: &str) -> u16 {
        self.http(
            &format!("/tools/{name}/{action}"),
            "POST",
            &[&format!("Origin: {}", self.url)],
            None,
        )
        .0
    }
}

#[test]
fn discovery_console_and_policy() {
    let s = Server::start(json!({}));
    let init=s.rpc("initialize",json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}));
    assert_eq!(init["protocolVersion"], "2025-11-25");
    assert_eq!(init["serverInfo"]["name"], "Workspace Files");
    assert_eq!(
        s.rpc("tools/list", json!({}))["tools"]
            .as_array()
            .unwrap()
            .len(),
        7
    );
    assert_eq!(s.toggle("exec_command", "enable"), 403);
    assert_eq!(s.toggle("write", "disable"), 303);
    assert_eq!(
        s.tool("write", json!({"path":"blocked","content":"x"}))["isError"],
        true
    );
    assert!(!s.root.join("blocked").exists());
    assert_eq!(s.toggle("write", "enable"), 303);
    for header in [
        "Host: mcp.example",
        "CF-Ray: test",
        "Forwarded: for=127.0.0.1",
        "X-Forwarded-For: 127.0.0.1",
    ] {
        assert_eq!(s.http("/", "GET", &[header], None).0, 403);
    }
    assert_eq!(
        s.http(
            "/tools/write/disable",
            "POST",
            &["Origin: http://untrusted.example"],
            None
        )
        .0,
        403
    );
    assert_eq!(s.http("/", "GET", &[], None).0, 200);
}

#[test]
fn files_search_and_workspace_boundary() {
    let s = Server::start(json!({}));
    let path = "sub/sample.txt";
    assert_eq!(
        s.text("write", json!({"path":path,"content":"one\r\ntwo\n"}))["created"],
        true
    );
    assert_eq!(
        s.text("read", json!({"path":path,"start_line":1,"limit":1}))["content"],
        "one\r\n"
    );
    assert_eq!(
        s.text(
            "edit",
            json!({"path":path,"old_text":"two","new_text":"three"})
        )["replacements"],
        1
    );
    assert_eq!(
        s.text("glob", json!({"pattern":"**/*.txt"}))["paths"],
        json!([path])
    );
    assert_eq!(
        s.text("grep", json!({"pattern":"three","literal":true}))["matches"][0]["line"],
        2
    );
    std::os::unix::fs::symlink("sub/new.txt", s.root.join("inside")).unwrap();
    assert_eq!(
        s.text("write", json!({"path":"inside","content":"saved"}))["path"],
        "sub/new.txt"
    );
    assert!(s.root.join("inside").is_symlink());
    std::os::unix::fs::symlink(s.temp.path().join("policy.json"), s.root.join("outside")).unwrap();
    for path in ["../policy.json", "outside", "/etc/passwd"] {
        assert_eq!(s.tool("read", json!({"path":path}))["isError"], true);
        assert_eq!(
            s.tool("write", json!({"path":path,"content":"changed"}))["isError"],
            true
        );
    }
    assert_eq!(
        fs::read_to_string(s.temp.path().join("policy.json")).unwrap(),
        "{}"
    );
}

#[test]
fn images_roundtrip_and_large_body() {
    use image::{ImageFormat, RgbImage};
    let s = Server::start(json!({}));
    for (fmt, ext) in [
        (ImageFormat::Png, "png"),
        (ImageFormat::Jpeg, "jpg"),
        (ImageFormat::WebP, "webp"),
        (ImageFormat::Gif, "gif"),
    ] {
        let mut buf = Cursor::new(Vec::new());
        RgbImage::new(3, 4).write_to(&mut buf, fmt).unwrap();
        let bytes = buf.into_inner();
        if matches!(fmt, ImageFormat::Jpeg | ImageFormat::WebP) {
            let truncated = STANDARD.encode(&bytes[..bytes.len() - 1]);
            assert_eq!(
                s.tool(
                    "write_image",
                    json!({"data":truncated,"path":format!("broken.{ext}")})
                )["isError"],
                true
            );
        }
        let data = STANDARD.encode(bytes);
        let path = format!("image.{ext}");
        assert_eq!(
            s.text("write_image", json!({"data":data,"path":path}))["created"],
            true
        );
        let result = s.tool("read_image", json!({"path":path}));
        assert_eq!(result["content"][0]["mimeType"], fmt.to_mime_type());
        assert_eq!(result["content"][0]["data"], data);
        assert_eq!(
            s.tool("write_image", json!({"data":"aW52YWxpZA==","path":path}))["isError"],
            true
        );
        assert_eq!(
            s.tool("write_image", json!({"data":data,"path":"bad.bin"}))["isError"],
            true
        );
    }
    // An uncompressed PNG exercises the request-body ceiling on the transport as well as the tool.
    use image::{
        ExtendedColorType, ImageEncoder,
        codecs::png::{CompressionType, FilterType, PngEncoder},
    };
    let mut buf = Vec::new();
    PngEncoder::new_with_quality(
        &mut buf,
        CompressionType::Uncompressed,
        FilterType::NoFilter,
    )
    .write_image(
        &vec![0; 1280 * 1280 * 3],
        1280,
        1280,
        ExtendedColorType::Rgb8,
    )
    .unwrap();
    assert!(buf.len() > 4 * 1024 * 1024);
    assert_eq!(
        s.text(
            "write_image",
            json!({"path":"large.png","data":STANDARD.encode(&buf)})
        )["bytes_written"],
        buf.len()
    );
}

#[test]
fn missing_docker_fails_closed() {
    let s =
        Server::start(json!({"allow_command_execution":true,"disabled_tools":["exec_command"]}));
    assert_eq!(s.toggle("exec_command", "enable"), 303);
    assert_eq!(
        s.tool(
            "exec_command",
            json!({"cmd":"touch escaped","workdir":".."})
        )["isError"],
        true
    );
    assert_eq!(
        s.tool("exec_command", json!({"cmd":"touch escaped"}))["isError"],
        true
    );
    assert!(!s.root.join("escaped").exists());
}
