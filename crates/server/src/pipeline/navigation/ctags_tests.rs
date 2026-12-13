use super::*;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

const SOURCE: &[u8] = b"fn target(){}\n";

fn helper(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("ctags");
    let script = format!(
        r#"#!/bin/sh
if [ "$2" = "--list-features" ]; then
    printf 'interactive\njson\nsandbox\n'
    exit
fi
printf '%s\n' '{{"_type":"program","name":"Universal Ctags","version":"6.2.1"}}'
while IFS= read -r request; do
    IFS= read -r source || exit 1
    {body}
done
"#
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

const REPLY: &str = r#"printf '%s\n' '{"_type":"tag","name":"target","kind":"function","path":"input.rs","line":1}' '{"_type":"completed","command":"generate-tags"}'"#;

async fn round(
    discovery: &mut Discovery,
    bin: &Path,
    name: &str,
    index: &mut DeclarationIndex,
) -> Result<(), Error> {
    discovery
        .index(
            bin,
            &[name.to_owned()],
            &[Blob::Content(SOURCE.into())],
            index,
        )
        .await
}

#[tokio::test]
async fn production_rounds_share_all_five_limits() {
    let dir = tempfile::tempdir().unwrap();
    let bin = helper(dir.path(), REPLY);
    for bound in ["files", "input", "output", "tags", "deadline"] {
        let mut discovery = Discovery::default();
        let mut index = DeclarationIndex::new();
        round(&mut discovery, &bin, "first.inc", &mut index)
            .await
            .unwrap();
        assert_eq!(index["first.inc"]["target"], [0]);
        let used_output = 2 * MIB as usize - discovery.output;
        assert!(used_output > 100 && discovery.files == 95 && discovery.tags == 49_999);
        assert_eq!(discovery.input, 2 * MIB as usize - SOURCE.len());
        match bound {
            "files" => discovery.files = 0,
            "input" => discovery.input = SOURCE.len() - 1,
            "output" => discovery.output = 40,
            "tags" => discovery.tags = 0,
            _ => discovery.deadline = Instant::now(),
        }
        assert!(
            matches!(
                round(&mut discovery, &bin, "second.rs", &mut index).await,
                Err(Error::Budget)
            ),
            "{bound}"
        );
        assert!(!index.contains_key("second.rs"), "{bound}");
    }
}

#[tokio::test]
async fn malformed_or_crashed_worker_is_reaped_before_retry() {
    let dir = tempfile::tempdir().unwrap();
    for reply in [
        "printf 'invalid\\n'",
        r#"printf '%s\n' '{"_type":"tag","name":"target","kind":"function","path":"other.rs","line":1}'"#,
        r#"printf '%s\n' '{"_type":"completed","command":"other"}'"#,
        "exit 2",
    ] {
        let bin = helper(dir.path(), reply);
        assert!(
            round(
                &mut Discovery::default(),
                &bin,
                "x.inc",
                &mut DeclarationIndex::new()
            )
            .await
            .is_err()
        );
    }
    let bin = helper(dir.path(), REPLY);
    round(
        &mut Discovery::default(),
        &bin,
        "x.inc",
        &mut DeclarationIndex::new(),
    )
    .await
    .unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn dropping_a_live_exchange_reaps_the_stalled_worker() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("pid");
    let bin = helper(
        dir.path(),
        &format!("echo $$ > '{}'; exec sleep 30", pid_path.display()),
    );
    let task = tokio::spawn(async move {
        round(
            &mut Discovery::default(),
            &bin,
            "x.inc",
            &mut DeclarationIndex::new(),
        )
        .await
    });
    let pid: u32 = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(pid) = std::fs::read_to_string(&pid_path)
                .ok()
                .and_then(|s| s.trim().parse().ok())
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let _admitted = tokio::time::timeout(Duration::from_secs(2), WORKER.lock())
        .await
        .unwrap();
    assert!(!Path::new(&format!("/proc/{pid}")).exists());
}
