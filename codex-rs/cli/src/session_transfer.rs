use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use clap::Parser;
use codex_core::SESSIONS_SUBDIR;
use codex_core::config::find_codex_home;
use codex_core::find_thread_path_by_id_str;
use codex_core::read_session_meta_line;
use codex_protocol::ThreadId;
use codex_utils_cli::CliConfigOverrides;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

#[derive(Debug, Parser)]
pub struct SessionTransferCli {
    #[clap(skip)]
    pub config_overrides: CliConfigOverrides,

    #[command(subcommand)]
    subcommand: SessionTransferSubcommand,
}

#[derive(Debug, clap::Subcommand)]
enum SessionTransferSubcommand {
    /// Export a local session log as a portable JSONL file.
    Export(SessionExportCommand),

    /// Import a session log exported from another machine.
    Import(SessionImportCommand),
}

#[derive(Debug, Parser)]
struct SessionExportCommand {
    /// Conversation/session id (UUID) to export.
    #[arg(value_name = "SESSION_ID")]
    session_id: String,

    /// Output JSONL file. Defaults to the source rollout filename in the current directory.
    #[arg(long = "output", short = 'o', value_name = "FILE")]
    output: Option<PathBuf>,

    /// Overwrite the output file if it already exists.
    #[arg(long = "force", default_value_t = false)]
    force: bool,
}

#[derive(Debug, Parser)]
struct SessionImportCommand {
    /// Exported session JSONL file.
    #[arg(value_name = "FILE")]
    input: PathBuf,

    /// Replace any existing local session with the same id.
    #[arg(long = "force", default_value_t = false)]
    force: bool,
}

struct ExportedSession {
    session_id: ThreadId,
    output_path: PathBuf,
}

struct ImportedSession {
    session_id: ThreadId,
    destination_path: PathBuf,
}

impl SessionTransferCli {
    pub async fn run(&mut self) -> Result<()> {
        let codex_home = find_codex_home().context("failed to resolve CODEX_HOME")?;
        match &self.subcommand {
            SessionTransferSubcommand::Export(cmd) => {
                let exported = export_session(
                    &codex_home,
                    &cmd.session_id,
                    cmd.output.as_deref(),
                    cmd.force,
                )
                .await?;
                println!(
                    "Exported session {} to {}",
                    exported.session_id,
                    exported.output_path.display()
                );
            }
            SessionTransferSubcommand::Import(cmd) => {
                let imported = import_session(&codex_home, &cmd.input, cmd.force).await?;
                println!(
                    "Imported session {} to {}",
                    imported.session_id,
                    imported.destination_path.display()
                );
                println!("Resume with: codex resume {}", imported.session_id);
            }
        }
        Ok(())
    }
}

async fn export_session(
    codex_home: &Path,
    session_id: &str,
    output: Option<&Path>,
    force: bool,
) -> Result<ExportedSession> {
    let source_path = find_thread_path_by_id_str(codex_home, session_id)
        .await
        .with_context(|| format!("failed to look up session {session_id}"))?
        .ok_or_else(|| anyhow!("no local session found for id {session_id}"))?;
    let meta_line = read_session_meta_line(&source_path)
        .await
        .with_context(|| {
            format!(
                "failed to read session metadata from {}",
                source_path.display()
            )
        })?;
    let output_path = match output {
        Some(output) => output.to_path_buf(),
        None => source_path
            .file_name()
            .map(PathBuf::from)
            .ok_or_else(|| anyhow!("session path has no filename: {}", source_path.display()))?,
    };

    copy_session_file(&source_path, &output_path, force).with_context(|| {
        format!(
            "failed to export session {} from {} to {}",
            meta_line.meta.id,
            source_path.display(),
            output_path.display()
        )
    })?;

    Ok(ExportedSession {
        session_id: meta_line.meta.id,
        output_path,
    })
}

async fn import_session(codex_home: &Path, input: &Path, force: bool) -> Result<ImportedSession> {
    let meta_line = read_session_meta_line(input)
        .await
        .with_context(|| format!("failed to read session metadata from {}", input.display()))?;
    let session_id = meta_line.meta.id;
    let destination_path =
        imported_session_path(codex_home, &meta_line.meta.timestamp, &session_id)?;

    if let Some(existing_path) = find_thread_path_by_id_str(codex_home, &session_id.to_string())
        .await
        .with_context(|| format!("failed to look up existing session {session_id}"))?
    {
        if !force {
            return Err(anyhow!(
                "session {session_id} already exists at {}; use --force to replace it",
                existing_path.display()
            ));
        }
        if existing_path != destination_path {
            fs::remove_file(&existing_path).with_context(|| {
                format!(
                    "failed to remove existing session file {}",
                    existing_path.display()
                )
            })?;
        }
    }

    copy_session_file(input, &destination_path, force).with_context(|| {
        format!(
            "failed to import session {session_id} from {} to {}",
            input.display(),
            destination_path.display()
        )
    })?;

    Ok(ImportedSession {
        session_id,
        destination_path,
    })
}

fn imported_session_path(
    codex_home: &Path,
    timestamp: &str,
    session_id: &ThreadId,
) -> Result<PathBuf> {
    let filename_timestamp = rollout_filename_timestamp(timestamp).ok_or_else(|| {
        anyhow!("session timestamp is not a supported RFC3339-like value: {timestamp}")
    })?;
    let year = filename_timestamp
        .get(0..4)
        .ok_or_else(|| anyhow!("session timestamp is missing a year: {timestamp}"))?;
    let month = filename_timestamp
        .get(5..7)
        .ok_or_else(|| anyhow!("session timestamp is missing a month: {timestamp}"))?;
    let day = filename_timestamp
        .get(8..10)
        .ok_or_else(|| anyhow!("session timestamp is missing a day: {timestamp}"))?;

    Ok(codex_home
        .join(SESSIONS_SUBDIR)
        .join(year)
        .join(month)
        .join(day)
        .join(format!("rollout-{filename_timestamp}-{session_id}.jsonl")))
}

fn rollout_filename_timestamp(timestamp: &str) -> Option<String> {
    let prefix = timestamp.get(0..19)?;
    let mut chars = prefix.chars();
    let valid = chars.next()?.is_ascii_digit()
        && chars.next()?.is_ascii_digit()
        && chars.next()?.is_ascii_digit()
        && chars.next()?.is_ascii_digit()
        && chars.next()? == '-'
        && chars.next()?.is_ascii_digit()
        && chars.next()?.is_ascii_digit()
        && chars.next()? == '-'
        && chars.next()?.is_ascii_digit()
        && chars.next()?.is_ascii_digit()
        && chars.next()? == 'T'
        && chars.next()?.is_ascii_digit()
        && chars.next()?.is_ascii_digit()
        && chars.next()? == ':'
        && chars.next()?.is_ascii_digit()
        && chars.next()?.is_ascii_digit()
        && chars.next()? == ':'
        && chars.next()?.is_ascii_digit()
        && chars.next()?.is_ascii_digit()
        && chars.next().is_none();
    valid.then(|| prefix.replace(':', "-"))
}

fn copy_session_file(source: &Path, destination: &Path, force: bool) -> Result<()> {
    if source == destination {
        return Ok(());
    }
    if destination.exists() && !force {
        return Err(anyhow!(
            "destination {} already exists; use --force to overwrite it",
            destination.display()
        ));
    }
    if let Some(parent) = destination.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    fs::copy(source, destination).map(|_| ()).with_context(|| {
        format!(
            "failed to copy {} to {}",
            source.display(),
            destination.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use std::io::Write;
    use tempfile::TempDir;

    fn write_session_file(path: &Path, id: &str, timestamp: &str) {
        let mut file = std::fs::File::create(path).expect("create session file");
        writeln!(
            file,
            "{}",
            json!({
                "timestamp": timestamp,
                "type": "session_meta",
                "payload": {
                    "id": id,
                    "timestamp": timestamp,
                    "cwd": ".",
                    "originator": "test",
                    "cli_version": "test",
                    "model_provider": "test-provider"
                }
            })
        )
        .expect("write session file");
    }

    #[test]
    fn rollout_filename_timestamp_accepts_rfc3339() {
        assert_eq!(
            rollout_filename_timestamp("2026-04-30T12:34:56.789Z"),
            Some("2026-04-30T12-34-56".to_string())
        );
    }

    #[test]
    fn rollout_filename_timestamp_rejects_invalid_timestamp() {
        assert_eq!(rollout_filename_timestamp("2026-04-30"), None);
    }

    #[test]
    fn imported_session_path_uses_timestamp_date_layout() {
        let id =
            ThreadId::from_string("123e4567-e89b-12d3-a456-426614174000").expect("valid thread id");
        assert_eq!(
            imported_session_path(Path::new("/tmp/codex-home"), "2026-04-30T12:34:56Z", &id)
                .expect("path"),
            Path::new("/tmp/codex-home")
                .join("sessions/2026/04/30")
                .join("rollout-2026-04-30T12-34-56-123e4567-e89b-12d3-a456-426614174000.jsonl")
        );
    }

    #[tokio::test]
    async fn import_places_session_in_local_session_store() {
        let source_dir = TempDir::new().expect("source temp dir");
        let codex_home = TempDir::new().expect("home temp dir");
        let id = "123e4567-e89b-12d3-a456-426614174000";
        let source_path = source_dir.path().join("export.jsonl");
        write_session_file(&source_path, id, "2026-04-30T12:34:56Z");

        let imported = import_session(codex_home.path(), &source_path, /*force*/ false)
            .await
            .expect("import session");

        assert_eq!(
            imported.destination_path,
            codex_home
                .path()
                .join("sessions/2026/04/30")
                .join("rollout-2026-04-30T12-34-56-123e4567-e89b-12d3-a456-426614174000.jsonl")
        );
        assert_eq!(
            find_thread_path_by_id_str(codex_home.path(), id)
                .await
                .expect("find imported session"),
            Some(imported.destination_path)
        );
    }

    #[tokio::test]
    async fn export_copies_existing_session_file() {
        let codex_home = TempDir::new().expect("home temp dir");
        let id = "123e4567-e89b-12d3-a456-426614174001";
        let session_dir = codex_home.path().join("sessions/2026/04/30");
        fs::create_dir_all(&session_dir).expect("create session dir");
        let session_path = session_dir.join(format!("rollout-2026-04-30T12-34-56-{id}.jsonl"));
        write_session_file(&session_path, id, "2026-04-30T12:34:56Z");
        let output_path = codex_home.path().join("exported.jsonl");

        let exported = export_session(
            codex_home.path(),
            id,
            Some(output_path.as_path()),
            /*force*/ false,
        )
        .await
        .expect("export session");

        assert_eq!(exported.output_path, output_path);
        assert_eq!(
            fs::read_to_string(exported.output_path).expect("read exported"),
            fs::read_to_string(session_path).expect("read source")
        );
    }
}
