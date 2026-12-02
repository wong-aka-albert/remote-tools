use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use cap_std::fs::{Dir, OpenOptions, OpenOptionsExt};
use image::{DynamicImage, ImageDecoder, ImageReader, Limits};
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Cursor, Read, Seek, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};
use uuid::Uuid;

pub const MAX_TEXT: usize = 1024 * 1024;
pub const MAX_IMAGE: usize = 8 * MAX_TEXT;
pub const MAX_BASE64: usize = MAX_IMAGE.div_ceil(3) * 4;

pub struct Args(pub Value);
impl Args {
    pub fn text(&self, key: &str) -> Result<&str> {
        self.0
            .get(key)
            .and_then(Value::as_str)
            .with_context(|| format!("{key} must be a string"))
    }
    pub fn optional_text<'a>(&'a self, key: &str, fallback: &'a str) -> Result<&'a str> {
        if self.0.get(key).is_some() {
            self.text(key)
        } else {
            Ok(fallback)
        }
    }
    pub fn number(&self, key: &str, default: usize, max: usize) -> Result<usize> {
        let Some(value) = self.0.get(key) else {
            return Ok(default);
        };
        let number = value
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (1..=max).contains(n))
            .with_context(|| format!("{key} must be between 1 and {max}"))?;
        Ok(number)
    }
}

pub struct Workspace {
    pub root: PathBuf,
    dir: Dir,
}
impl Workspace {
    pub fn open(root: PathBuf) -> Result<Self> {
        let dir = Dir::open_ambient_dir(&root, cap_std::ambient_authority())?;
        Ok(Self { root, dir })
    }

    pub fn resolve(&self, path: &str) -> Result<PathBuf> {
        let path = Path::new(path);
        ensure!(
            path.components().any(|p| matches!(p, Component::Normal(_)))
                && path
                    .components()
                    .all(|p| matches!(p, Component::Normal(_) | Component::CurDir)),
            "Use a file path relative to the workspace."
        );
        // Expand links before opening relative to the directory capability, including
        // links to not-yet-created workspace files. Bound link traversal just like open(2).
        let mut target = self.root.clone();
        let mut pending =
            std::collections::VecDeque::from_iter(path.iter().map(|part| part.to_owned()));
        let mut links = 0;
        while let Some(part) = pending.pop_front() {
            if part == "." {
                continue;
            }
            if part == ".." {
                ensure!(target != self.root, "Path resolves outside the workspace.");
                target.pop();
                continue;
            }
            target.push(part);
            match fs::symlink_metadata(&target) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    links += 1;
                    ensure!(links <= 40, "Too many symbolic links.");
                    let link = fs::read_link(&target)?;
                    target.pop();
                    let next = if link.is_absolute() {
                        target.clone_from(&self.root);
                        link.strip_prefix(&self.root)
                            .context("Path resolves outside the workspace.")?
                    } else {
                        link.as_path()
                    };
                    for part in next.iter().rev() {
                        pending.push_front(part.to_owned());
                    }
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        let relative = target.strip_prefix(&self.root)?;
        ensure!(
            !relative.as_os_str().is_empty(),
            "Expected a workspace file."
        );
        Ok(relative.into())
    }

    fn read(&self, path: &Path, limit: usize) -> Result<Vec<u8>> {
        let file = self.dir.open_with(
            path,
            OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK),
        )?;
        ensure!(file.metadata()?.is_file(), "Expected a regular file.");
        let mut data = Vec::new();
        file.take((limit + 1) as u64).read_to_end(&mut data)?;
        ensure!(
            data.len() <= limit,
            "File exceeds the size limit ({limit} bytes)."
        );
        Ok(data)
    }

    fn write(&self, path: &Path, data: &[u8], limit: usize) -> Result<Value> {
        ensure!(
            data.len() <= limit,
            "File exceeds the size limit ({limit} bytes)."
        );
        let parent = path.parent().context("Missing parent")?;
        let dir = if parent.as_os_str().is_empty() {
            self.dir.try_clone()?
        } else {
            self.dir.create_dir_all(parent)?;
            self.dir.open_dir(parent)?
        };
        let name = path.file_name().context("Missing filename")?;
        let permissions = match dir.metadata(name) {
            Ok(meta) => {
                ensure!(meta.is_file(), "Expected a regular file.");
                Some(meta.permissions())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let created = permissions.is_none();
        let tmp = format!(".remote-tools-{}", Uuid::new_v4());
        let mut file = dir.open_with(
            &tmp,
            OpenOptions::new().write(true).create_new(true).mode(0o600),
        )?;
        let saved: Result<()> = (|| {
            file.write_all(data)?;
            if let Some(p) = permissions {
                use cap_std::fs::PermissionsExt;
                file.set_permissions(cap_std::fs::Permissions::from_mode(p.mode() & 0o777))?;
            }
            dir.rename(&tmp, &dir, name)?;
            Ok(())
        })();
        if saved.is_err() {
            let _ = dir.remove_file(&tmp);
        }
        saved?;
        Ok(json!({"path":path,"created":created,"bytes_written":data.len()}))
    }

    pub fn call(&self, name: &str, args: Args) -> Result<CallToolResult> {
        if matches!(name, "glob" | "grep") {
            return text_result(search(&self.root, name, &args)?);
        }
        let path = self.resolve(args.text("path")?)?;
        let result = match name {
            "read" => {
                let text = String::from_utf8(self.read(&path, MAX_TEXT)?)?;
                let start = args.number("start_line", 1, usize::MAX)?;
                let limit = args.number("limit", 200, 500)?;
                let mut lines = text
                    .split_inclusive([
                        '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}',
                        '\u{2029}',
                    ])
                    .peekable();
                let mut content = String::new();
                let mut count = 0;
                while let Some(line) = lines.next() {
                    count += 1;
                    let selected = count >= start && count - start < limit;
                    if selected {
                        content.push_str(line);
                    }
                    if line.ends_with('\r') && lines.peek() == Some(&"\n") {
                        lines.next();
                        if selected {
                            content.push('\n');
                        }
                    }
                }
                json!({"path":path,"start_line":start,"line_count":count,"content":content,
                    "truncated":count > start.saturating_sub(1).saturating_add(limit)})
            }
            "write" => self.write(&path, args.text("content")?.as_bytes(), MAX_TEXT)?,
            "edit" => {
                let old = args.text("old_text")?;
                ensure!(!old.is_empty(), "old_text must be nonempty.");
                let mut text = String::from_utf8(self.read(&path, MAX_TEXT)?)?;
                let pos = text.find(old).context("old_text was not found.")?;
                let next = pos + old.chars().next().unwrap().len_utf8();
                ensure!(
                    !text[next..].contains(old),
                    "old_text matches multiple locations."
                );
                text.replace_range(pos..pos + old.len(), args.text("new_text")?);
                self.write(&path, text.as_bytes(), MAX_TEXT)?;
                json!({"path":path,"bytes_written":text.len(),"replacements":1})
            }
            "read_image" => {
                let data = self.read(&path, MAX_IMAGE)?;
                let format = image_format(&data)?;
                return Ok(CallToolResult::success(vec![ContentBlock::image(
                    STANDARD.encode(data),
                    format.to_mime_type(),
                )]));
            }
            "write_image" => {
                let encoded = args.text("data")?;
                ensure!(encoded.len() <= MAX_BASE64, "Image exceeds 8 MiB.");
                let data = STANDARD.decode(encoded).context("Invalid image base64")?;
                ensure!(data.len() <= MAX_IMAGE, "Image exceeds 8 MiB.");
                let fmt = image_format(&data)?;
                let extension = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let allowed: &[&str] = match fmt {
                    image::ImageFormat::Jpeg => &["jpg", "jpeg"],
                    image::ImageFormat::Png => &["png"],
                    image::ImageFormat::WebP => &["webp"],
                    image::ImageFormat::Gif => &["gif"],
                    _ => unreachable!(),
                };
                ensure!(
                    allowed.contains(&extension.as_str()),
                    "Destination extension must match the image."
                );
                self.write(&path, &data, MAX_IMAGE)?
            }
            _ => bail!("Unknown tool."),
        };
        text_result(result)
    }
}

pub fn text_result(value: Value) -> Result<CallToolResult> {
    Ok(CallToolResult::success(vec![ContentBlock::text(
        serde_json::to_string_pretty(&value)?,
    )]))
}

fn image_format(data: &[u8]) -> Result<image::ImageFormat> {
    let mut reader = ImageReader::new(Cursor::new(data)).with_guessed_format()?;
    let fmt = reader.format().context("Unknown image format")?;
    ensure!(
        matches!(
            fmt,
            image::ImageFormat::Png
                | image::ImageFormat::Jpeg
                | image::ImageFormat::WebP
                | image::ImageFormat::Gif
        ),
        "Expected PNG, JPEG, WebP or GIF."
    );
    // These decoders can produce pixels even when the encoded file was cut short.
    if fmt == image::ImageFormat::WebP {
        let length = data.get(4..8).context("Missing WebP length")?;
        ensure!(
            u64::from(u32::from_le_bytes(length.try_into()?)) + 8 <= data.len() as u64,
            "Truncated WebP image."
        );
    } else if fmt == image::ImageFormat::Jpeg {
        ensure!(jpeg_complete(data), "Missing JPEG end-of-image marker.");
    }
    let mut limits = Limits::default();
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let decoder = reader.into_decoder()?;
    let (w, h) = decoder.dimensions();
    ensure!(
        u64::from(w) * u64::from(h) <= 16_000_000,
        "Image exceeds 16 megapixels."
    );
    DynamicImage::from_decoder(decoder)?;
    Ok(fmt)
}

// Skip segment payloads so an embedded EXIF thumbnail cannot supply the outer EOI.
fn jpeg_complete(mut data: &[u8]) -> bool {
    while let Some(pos) = data.iter().position(|b| *b == 0xff) {
        data = &data[pos + 1..];
        while data.first() == Some(&0xff) {
            data = &data[1..];
        }
        let Some((&marker, rest)) = data.split_first() else {
            return false;
        };
        data = rest;
        match marker {
            0xd9 => return true,
            0x00 | 0x01 | 0xd0..=0xd8 => continue,
            _ => {
                let [hi, lo, ..] = *data else { return false };
                let size = usize::from(u16::from_be_bytes([hi, lo]));
                if size < 2 || size > data.len() {
                    return false;
                }
                data = &data[size..];
            }
        }
    }
    false
}

fn rg_text(field: &Value) -> Result<String> {
    if let Some(text) = field["text"].as_str() {
        return Ok(text.to_owned());
    }
    let bytes = STANDARD.decode(field["bytes"].as_str().context("Invalid ripgrep record")?)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn search(root: &Path, name: &str, args: &Args) -> Result<Value> {
    let files = name == "glob";
    let limit = args.number("limit", if files { 100 } else { 50 }, 500)?;
    let pattern = args.text("pattern")?;
    let mut cmd = Command::new("rg");
    cmd.current_dir(root)
        .args(["--no-config", "--no-ignore-parent", "--no-follow"]);
    if files {
        cmd.args(["--files", "--null"])
            .arg(format!("--glob={pattern}"))
            .arg(".");
    } else {
        cmd.args(["--json", "--max-filesize=1M"]);
        let glob = args.optional_text("file_glob", "")?;
        if !glob.is_empty() {
            cmd.arg(format!("--glob={glob}"));
        }
        if let Some(v) = args.0.get("literal")
            && v.as_bool().context("literal must be a boolean")?
        {
            cmd.arg("--fixed-strings");
        }
        cmd.args(["-e", pattern, "--", "."]);
    }
    let mut errors = tempfile::tempfile()?;
    let mut process = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(errors.try_clone()?)
        .spawn()?;
    let output = process.stdout.take().context("Missing ripgrep output")?;
    let read = || -> Result<Vec<Value>> {
        let mut matches = Vec::new();
        for record in BufReader::new(output).split(if files { 0 } else { b'\n' }) {
            let bytes = record?;
            if files {
                matches.push(json!(
                    String::from_utf8_lossy(&bytes).trim_start_matches("./")
                ));
            } else {
                let event: Value = serde_json::from_slice(&bytes)?;
                if event["type"] != "match" {
                    continue;
                }
                let m = &event["data"];
                let line = rg_text(&m["lines"])?;
                let line = line.strip_suffix('\n').unwrap_or(&line);
                let line = line.strip_suffix('\r').unwrap_or(line);
                let mut chars = line.chars();
                let text: String = chars.by_ref().take(500).collect();
                matches.push(
                    json!({"path": rg_text(&m["path"])?.trim_start_matches("./"),
                    "line":m["line_number"],"text":text,"text_truncated":chars.next().is_some()}),
                );
            }
            if matches.len() > limit {
                break;
            }
        }
        Ok(matches)
    };
    let batch = read();
    let truncated = batch.as_ref().is_ok_and(|v| v.len() > limit);
    if truncated || batch.is_err() {
        let _ = process.kill();
    }
    let status = process.wait()?;
    let mut batch = batch?;
    if !truncated && !matches!(status.code(), Some(0 | 1)) {
        errors.rewind()?;
        let mut detail = Vec::new();
        errors.take(2048).read_to_end(&mut detail)?;
        bail!("ripgrep: {}", String::from_utf8_lossy(&detail));
    }
    batch.truncate(limit);
    Ok(json!({(if files {"paths"} else {"matches"}):batch,"truncated":truncated}))
}
