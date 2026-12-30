//! The local interface for bread-shell and other panels: one JSON request on
//! each line of `$XDG_RUNTIME_DIR/breadclip.sock`, and one JSON answer to each.
//! See PROTOCOL.md. What is in the history is never logged.

use breadclip_core::HistoryDb;
use serde_json::{json, Value};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

/// Goes up only when an old client could no longer work with it.
const PROTOCOL: u32 = 1;
/// No request is nearly this long.
const LONGEST: u64 = 64 * 1024;
const IDLE: Duration = Duration::from_secs(10);
const DEFAULT_LIMIT: u64 = 200;

pub fn path() -> Option<PathBuf> {
    let folder = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    folder.is_absolute().then(|| folder.join("breadclip.sock"))
}

/// Call only while holding the single-instance lock: an old socket is replaced.
pub fn listen(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    // The history holds secrets. The runtime directory is private already.
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    thread::spawn(move || {
                        let _ = talk(stream);
                    });
                }
                Err(e) => {
                    eprintln!("breadclipd: accept: {e}");
                    thread::sleep(Duration::from_secs(1));
                }
            }
        }
    });
    Ok(())
}

fn talk(mut stream: UnixStream) -> io::Result<()> {
    stream.set_read_timeout(Some(IDLE))?;
    stream.set_write_timeout(Some(IDLE))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    loop {
        let mut line = Vec::new();
        reader.by_ref().take(LONGEST).read_until(b'\n', &mut line)?;
        if line.is_empty() {
            return Ok(());
        }
        let whole = line.ends_with(b"\n") || (line.len() as u64) < LONGEST;
        let answer = match serde_json::from_slice(&line) {
            Ok(request) if whole => answer(&request),
            _ => Err("this is not a request".into()),
        };
        let answer = answer.unwrap_or_else(|why| json!({ "ok": false, "error": why }));
        stream.write_all(format!("{answer}\n").as_bytes())?;
        if !whole {
            return Ok(());
        }
    }
}

fn answer(request: &Value) -> Result<Value, String> {
    let id = || request["id"].as_i64().ok_or("\"id\" is missing");
    let db = || {
        HistoryDb::open_with(breadclip_core::config::load().retention).map_err(|e| e.to_string())
    };
    let done = |result: Result<(), breadclip_core::HistoryError>| {
        result
            .map(|()| json!({ "ok": true }))
            .map_err(|e| e.to_string())
    };
    match request["type"].as_str().unwrap_or_default() {
        "hello" => Ok(json!({
            "ok": true,
            "protocol": PROTOCOL,
            "version": env!("CARGO_PKG_VERSION"),
        })),
        "list" => {
            let limit = request["limit"].as_u64().unwrap_or(DEFAULT_LIMIT) as usize;
            let primary = request["primary"].as_bool().unwrap_or(false);
            // The limit is for what is asked for, so it comes after the filter.
            let all = db()?.list_entries(i64::MAX as usize);
            let all = all.map_err(|e| e.to_string())?;
            let entries: Vec<Value> = all
                .into_iter()
                .filter(|e| primary || !e.is_primary)
                .take(limit)
                .map(|e| {
                    json!({
                        "id": e.id,
                        "time": e.timestamp,
                        "mime": e.mime_type,
                        "text": e.content,
                        "image": e.image_path,
                        "pinned": e.pinned,
                        "primary": e.is_primary,
                    })
                })
                .collect();
            Ok(json!({ "ok": true, "entries": entries }))
        }
        "pin" => {
            let pinned = request["pinned"].as_bool().unwrap_or(true);
            let id = id()?;
            done(db()?.set_pinned(id, pinned))
        }
        "delete" => {
            let id = id()?;
            done(db()?.delete_entry(id))
        }
        "clear" => done(db()?.clear_all()),
        _ => Err("there is no such request".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use breadclip_core::CaptureSource;

    fn ask(stream: &mut BufReader<UnixStream>, request: &str) -> Value {
        writeln!(stream.get_mut(), "{request}").unwrap();
        let mut line = String::new();
        stream.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[test]
    fn a_client_can_do_what_the_popup_does() {
        crate::tests::with_isolated_history(|| {
            let db = HistoryDb::open().unwrap();
            db.insert_text("one\nline", CaptureSource::Clipboard)
                .unwrap();
            db.insert_text("two", CaptureSource::Clipboard).unwrap();
            db.insert_text("middle click", CaptureSource::Primary)
                .unwrap();

            let folder = tempfile::tempdir().unwrap();
            let path = folder.path().join("breadclip.sock");
            // One that was left by a crash does not matter.
            drop(UnixListener::bind(&path).unwrap());
            listen(&path).unwrap();
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);

            let mut client = BufReader::new(UnixStream::connect(&path).unwrap());
            let hello = ask(&mut client, r#"{"type":"hello"}"#);
            assert_eq!(hello["protocol"], 1);

            let list = ask(&mut client, r#"{"type":"list"}"#);
            let entries = list["entries"].as_array().unwrap();
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[1]["text"], "one\nline");
            let all = ask(&mut client, r#"{"type":"list","primary":true}"#);
            assert_eq!(all["entries"].as_array().unwrap().len(), 3);

            let id = &entries[1]["id"];
            let pinned = ask(&mut client, &json!({"type":"pin","id":id}).to_string());
            assert_eq!(pinned["ok"], true);
            let first = ask(&mut client, r#"{"type":"list","limit":1}"#);
            assert_eq!(first["entries"][0]["id"], *id);
            assert_eq!(first["entries"][0]["pinned"], true);

            ask(&mut client, &json!({"type":"delete","id":id}).to_string());
            let left = ask(&mut client, r#"{"type":"list"}"#);
            assert_eq!(left["entries"].as_array().unwrap().len(), 1);

            // A mistake is answered, and the next request still works.
            for wrong in ["nonsense", r#"{"type":"pin"}"#, r#"{"type":"later"}"#] {
                assert_eq!(ask(&mut client, wrong)["ok"], false, "{wrong}");
            }
            assert_eq!(ask(&mut client, r#"{"type":"clear"}"#)["ok"], true);
            let none = ask(&mut client, r#"{"type":"list","primary":true}"#);
            assert!(none["entries"].as_array().unwrap().is_empty());
        });
    }

    #[test]
    fn an_endless_request_is_cut_off() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let talking = thread::spawn(move || talk(server));
        client.write_all(&vec![b'x'; LONGEST as usize]).unwrap();
        let mut said = String::new();
        client.read_to_string(&mut said).unwrap();
        assert!(said.contains("\"ok\":false"));
        talking.join().unwrap().unwrap();
    }
}
