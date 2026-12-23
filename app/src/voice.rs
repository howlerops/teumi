//! Dictation in the terminal app: F4 (or `/voice`) starts the microphone, F4
//! again puts what was said into the message box, unsent. A recording program
//! of the system records and whisper.cpp on this machine writes it down, so
//! nothing leaves the computer. Both can be the user's own commands
//! (`voice_record`, `voice_transcribe` in `app.toml`), a speech service's too.

use crate::chat::Voice;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const RECORD_KEY: &str = "voice_record";
const TRANSCRIBE_KEY: &str = "voice_transcribe";
const LANGUAGE_KEY: &str = "voice_language";
const MODEL_KEY: &str = "voice_model";

/// A recording ends by itself after this long.
const LONGEST: Duration = Duration::from_secs(5 * 60);
/// A recorder that is told to stop gets this long to finish its file.
const FINISH: Duration = Duration::from_secs(3);
/// Writing down five minutes takes a slow machine a while.
const TRANSCRIBE: Duration = Duration::from_secs(10 * 60);
const TICK: Duration = Duration::from_millis(50);
/// A WAV file of this size holds no sound, only its header.
const EMPTY_WAV: u64 = 1024;

/// A speech model `/voice setup` can fetch: name, file, bytes and the SHA-1 its
/// publisher lists (huggingface.co/ggerganov/whisper.cpp).
struct Model {
    name: &'static str,
    file: &'static str,
    bytes: u64,
    sha1: &'static str,
}

const MODELS: &[Model] = &[
    Model {
        name: "small",
        file: "ggml-small-q5_1.bin",
        bytes: 190_085_487,
        sha1: "6fe57ddcfdd1c6b07cdcc73aaf620810ce5fc771",
    },
    Model {
        name: "base",
        file: "ggml-base-q5_1.bin",
        bytes: 59_707_625,
        sha1: "a3733eda680ef76256db5fc5dd9de8629e62c5e7",
    },
    Model {
        name: "turbo",
        file: "ggml-large-v3-turbo-q5_0.bin",
        bytes: 574_041_195,
        sha1: "e050f7970618a659205450ad97eb95a18d69c9ee",
    },
];
const MODELS_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Idle,
    Listening,
    /// The user is done: write it down.
    Stopping,
    /// The user wants none of it.
    Dropping,
    Writing,
    Fetching,
}

struct State {
    stage: Stage,
    /// Shown in the status line while something goes on.
    line: String,
}

static STATE: Mutex<State> = Mutex::new(State { stage: Stage::Idle, line: String::new() });

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn enter(stage: Stage, line: &str) {
    *state() = State { stage, line: line.to_string() };
    wake();
}

/// Has the screen show what changed.
static WAKE: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();
/// What the threads here have to tell the user.
static NOTE: Mutex<Option<String>> = Mutex::new(None);

pub fn on_change(wake: impl Fn() + Send + Sync + 'static) {
    let _ = WAKE.set(Box::new(wake));
}

fn wake() {
    crate::chat::redraw();
    if let Some(wake) = WAKE.get() {
        wake();
    }
}

fn tell(note: String) {
    *NOTE.lock().unwrap_or_else(|e| e.into_inner()) = Some(note);
    wake();
}

/// A note for the status line, once.
pub fn take_note() -> Option<String> {
    NOTE.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// A folder for one recording that only this user can read.
struct Folder(PathBuf);

impl Folder {
    fn new() -> std::io::Result<Self> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let name = format!("teumi-voice-{}-{}", std::process::id(), now.as_nanos());
        let path = std::env::temp_dir().join(name);
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&path)?;
        Ok(Self(path))
    }

    fn file(&self) -> PathBuf {
        self.0.join("said.wav")
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What goes on, for the status line; empty when nothing does.
pub fn line() -> String {
    state().line.clone()
}

/// The microphone is open (Esc then drops the recording).
pub fn listening() -> bool {
    state().stage == Stage::Listening
}

/// Does `what`; the note to show, empty for none.
pub fn run(what: Voice) -> String {
    let mut now = state();
    match (what, now.stage) {
        (Voice::Toggle, Stage::Idle) => {
            drop(now);
            start()
        }
        (Voice::Toggle, Stage::Listening) => {
            now.stage = Stage::Stopping;
            now.line = "writing it down".into();
            String::new()
        }
        (Voice::Drop, Stage::Listening) => {
            now.stage = Stage::Dropping;
            now.line = String::new();
            "recording dropped".into()
        }
        (Voice::Drop, _) => String::new(),
        (Voice::Setup(name), Stage::Idle) => {
            drop(now);
            setup(&name)
        }
        (_, Stage::Fetching) => "the speech model is still on its way".into(),
        _ => "still writing down the last recording".into(),
    }
}

/// The app ends: so does a recording, or it would go on without it.
pub fn end() {
    if !listening() {
        return;
    }
    let _ = run(Voice::Drop);
    let end = Instant::now() + FINISH;
    while state().stage != Stage::Idle && Instant::now() < end {
        std::thread::sleep(TICK);
    }
}

/// `app.toml`'s value of `key`.
fn setting(key: &str) -> Option<String> {
    let path = crate::theme::FileStore::default_path()?;
    crate::prefs::get(&path, key).filter(|value| !value.is_empty())
}

fn start() -> String {
    let folder = match Folder::new() {
        Ok(folder) => folder,
        Err(error) => return format!("no place for the recording: {error}"),
    };
    let file = folder.file();
    let record = match setting(RECORD_KEY) {
        Some(command) => shell(&command, &file),
        None => match recorder(on_path, cfg!(target_os = "macos"), &file) {
            Some(command) => command,
            None => return NO_RECORDER.into(),
        },
    };
    let write_down = match transcriber(&file) {
        Ok(command) => command,
        Err(why) => return why,
    };
    let mut record = record;
    record.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let child = match record.spawn() {
        Ok(child) => child,
        Err(error) => return format!("the recorder does not start: {error}"),
    };
    enter(Stage::Listening, "listening: f4 writes it down, esc drops it");
    std::thread::spawn(move || {
        let said = listen(child, &file).and_then(|keep| match keep {
            true => {
                enter(Stage::Writing, "writing it down");
                heard(&output(write_down, TRANSCRIBE)?).ok_or_else(|| NOTHING_HEARD.to_string())
            }
            false => Ok(String::new()),
        });
        drop(folder);
        match said {
            Ok(text) if text.is_empty() => {}
            Ok(text) => crate::chat::offer_words(&text),
            Err(why) => tell(why),
        }
        enter(Stage::Idle, "");
    });
    String::new()
}

#[cfg(target_os = "macos")]
const NO_RECORDER: &str = "dictation needs a recorder: `brew install sox`";
#[cfg(not(target_os = "macos"))]
const NO_RECORDER: &str = "dictation needs a recorder: arecord (alsa-utils), parecord or sox";
const NOTHING_HEARD: &str = "no words heard; is the right microphone on?";

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// A command of the user's, with `{file}` for the recording.
fn shell(command: &str, file: &Path) -> Command {
    // As a variable: a path never becomes shell code. `exec` where it can, so
    // that a signal reaches the program itself.
    let mut out = Command::new("sh");
    out.args(["-c", &command.replace("{file}", "\"$TEUMI_VOICE_FILE\"")]);
    out.env("TEUMI_VOICE_FILE", file);
    out
}

/// The first recording program there is, told to write 16 kHz mono.
fn recorder(has: impl Fn(&str) -> bool, mac: bool, file: &Path) -> Option<Command> {
    const SOX: (&str, &str) = ("rec", "-q -c 1 -r 16000 -b 16");
    let all: &[(&str, &str)] = if mac {
        &[
            SOX,
            ("ffmpeg", "-nostdin -loglevel error -y -f avfoundation -i :default -ac 1 -ar 16000"),
        ]
    } else {
        &[
            ("arecord", "-q -f S16_LE -r 16000 -c 1"),
            ("parecord", "--format=s16le --rate=16000 --channels=1 --file-format=wav"),
            SOX,
            ("ffmpeg", "-nostdin -loglevel error -y -f pulse -i default -ac 1 -ar 16000"),
        ]
    };
    let (program, arguments) = all.iter().find(|(program, _)| has(program))?;
    let mut command = Command::new(program);
    command.args(arguments.split(' ')).arg(file);
    Some(command)
}

fn transcriber(file: &Path) -> Result<Command, String> {
    if let Some(command) = setting(TRANSCRIBE_KEY) {
        return Ok(shell(&command, file));
    }
    let program = ["whisper-cli", "whisper-cpp"].into_iter().find(|p| on_path(p));
    let Some(program) = program else {
        return Err(if cfg!(target_os = "macos") {
            "dictation runs on whisper.cpp: `brew install whisper-cpp`, then /voice setup".into()
        } else {
            "dictation runs on whisper.cpp: put its whisper-cli on the PATH, then /voice setup"
                .to_string()
        });
    };
    let model = model().ok_or("/voice setup fetches the speech model first (190 MB)")?;
    let mut command = Command::new(program);
    command.arg("-m").arg(model).arg("-f").arg(file);
    command.args(["-nt", "-np", "-l", &setting(LANGUAGE_KEY).unwrap_or("auto".into())]);
    Ok(command)
}

fn models_dir() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    Some(teumi_types::brand::data_dir(&home).join("models"))
}

/// The speech model to use: the one named in `app.toml`, else one that is here.
fn model() -> Option<PathBuf> {
    if let Some(path) = setting(MODEL_KEY).filter(|model| model.contains('/')) {
        return Some(PathBuf::from(path));
    }
    let dir = models_dir()?;
    let named = setting(MODEL_KEY);
    let all = MODELS.iter().filter(|m| named.as_deref().is_none_or(|name| name == m.name));
    all.map(|m| dir.join(m.file)).find(|path| path.is_file())
}

/// Waits until the user is done and the recorder has closed its file. Whether
/// the recording is wanted.
fn listen(mut child: Child, file: &Path) -> Result<bool, String> {
    let end = Instant::now() + LONGEST;
    loop {
        if let Ok(Some(_)) = child.try_wait() {
            let said = child.wait_with_output().map(|o| o.stderr).unwrap_or_default();
            return Err(format!("the recorder stopped: {}", last_line(&said)));
        }
        let stage = state().stage;
        if stage != Stage::Listening || Instant::now() > end {
            stop(&mut child);
            if stage == Stage::Dropping {
                return Ok(false);
            }
            return match std::fs::metadata(file) {
                Ok(meta) if meta.len() > EMPTY_WAV => Ok(true),
                _ => Err("nothing was recorded; may this terminal use the microphone?".into()),
            };
        }
        std::thread::sleep(TICK);
    }
}

/// Ends a recorder as Ctrl+C does, so that it finishes its file.
fn stop(child: &mut Child) {
    // SAFETY: `kill` only sends a signal, to a child that is not reaped yet.
    #[cfg(unix)]
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGINT);
    }
    let end = Instant::now() + FINISH;
    while Instant::now() < end {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(TICK);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// What a command prints, when it ends well and in time.
fn output(mut command: Command, limit: Duration) -> Result<String, String> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = command.spawn().map_err(|e| e.to_string())?;
    let id = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(child.wait_with_output()));
    let out = match rx.recv_timeout(limit) {
        Ok(out) => out.map_err(|e| e.to_string())?,
        Err(_) => {
            // SAFETY: as in `stop`; the thread above still waits for it.
            #[cfg(unix)]
            unsafe {
                libc::kill(id as libc::pid_t, libc::SIGKILL);
            }
            return Err("writing it down took too long".into());
        }
    };
    if !out.status.success() {
        return Err(format!("writing it down failed: {}", last_line(&out.stderr)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn last_line(output: &[u8]) -> String {
    let text = String::from_utf8_lossy(output);
    let line = text.lines().rev().find(|line| !line.trim().is_empty());
    teumi_view::short(&teumi_view::sanitize_display(line.unwrap_or("it says nothing").trim()), 200)
}

/// The words of a transcript, without line breaks and what whisper puts for
/// sounds (`[BLANK_AUDIO]`, `(wind)`); `None` when there are none.
fn heard(transcript: &str) -> Option<String> {
    let sound = |line: &&str| {
        let wrapped = |open, close| line.starts_with(open) && line.ends_with(close);
        !line.is_empty() && !wrapped('[', ']') && !wrapped('(', ')')
    };
    let lines: Vec<&str> = transcript.lines().map(str::trim).filter(sound).collect();
    let text = teumi_view::sanitize_display(&lines.join(" "));
    (!text.trim().is_empty()).then(|| text.trim().to_string())
}

fn megabytes(bytes: u64) -> u64 {
    bytes / 1_000_000
}

/// `/voice setup [small|base|turbo]`: fetches the model with `curl`.
fn setup(name: &str) -> String {
    let name = if name.is_empty() { MODELS[0].name } else { name };
    let Some(model) = MODELS.iter().find(|model| model.name == name) else {
        return "/voice setup [base|small|turbo]: 60, 190 or 574 MB, the bigger the better".into();
    };
    let Some(dir) = models_dir() else {
        return "no home folder to keep it in".into();
    };
    let done = dir.join(model.file);
    if done.is_file() {
        return format!("the {name} speech model is here: f4 starts dictation");
    }
    if let Err(error) = std::fs::create_dir_all(&dir) {
        return format!("{}: {error}", dir.display());
    }
    let part = dir.join(format!("{}.part", model.file));
    let mut curl = Command::new("curl");
    curl.args(["-fsSL", "--proto", "=https", "-o"]).arg(&part);
    curl.arg(format!("{MODELS_URL}/{}", model.file));
    enter(Stage::Fetching, "fetching the speech model");
    std::thread::spawn(move || {
        let note = match fetch(curl, model, &part, &done) {
            Ok(()) => "the speech model is here: f4 starts dictation".to_string(),
            Err(why) => {
                let _ = std::fs::remove_file(&part);
                format!("no speech model: {why}")
            }
        };
        tell(note);
        enter(Stage::Idle, "");
    });
    String::new()
}

fn fetch(mut curl: Command, model: &Model, part: &Path, done: &Path) -> Result<(), String> {
    curl.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = curl.spawn().map_err(|e| format!("curl: {e}"))?;
    let of = megabytes(model.bytes);
    while let Ok(None) = child.try_wait() {
        let here = std::fs::metadata(part).map_or(0, |meta| meta.len());
        let line = format!("fetching the speech model: {} of {of} MB", megabytes(here));
        enter(Stage::Fetching, &line);
        std::thread::sleep(Duration::from_millis(500));
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(last_line(&out.stderr));
    }
    let mut sum = if on_path("sha1sum") { Command::new("sha1sum") } else { Command::new("shasum") };
    sum.arg(part);
    let sum = output(sum, TRANSCRIBE)?;
    if sum.split_whitespace().next() != Some(model.sha1) {
        return Err("what came is not the published file".into());
    }
    std::fs::rename(part, done).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_recorder_there_is_records() {
        let pick = |have: &[&str], mac| {
            let command = recorder(|p| have.contains(&p), mac, Path::new("/t/a b.wav"))?;
            let args: Vec<_> =
                command.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            Some((command.get_program().to_string_lossy().into_owned(), args.last()?.clone()))
        };
        let file = "/t/a b.wav".to_string();
        assert_eq!(pick(&["ffmpeg", "rec"], true), Some(("rec".into(), file.clone())));
        assert_eq!(pick(&["arecord"], true), None);
        assert_eq!(pick(&["ffmpeg", "parecord"], false), Some(("parecord".into(), file)));
        assert_eq!(pick(&[], false), None);
    }

    #[test]
    fn words_are_heard_and_sounds_are_not() {
        assert_eq!(
            heard("\n Add a test\n for the parser.\n").as_deref(),
            Some("Add a test for the parser.")
        );
        assert_eq!(heard(" [BLANK_AUDIO]\n (keyboard clicking)\n"), None);
        assert_eq!(heard(""), None);
    }

    #[test]
    fn a_file_name_is_no_shell_code() {
        let command = shell("cat {file}", Path::new("/nowhere/$(echo x)\".wav"));
        let why = output(command, TICK * 100).unwrap_err();
        assert!(why.contains("$(echo x)"), "{why}");
    }

    /// One recording from the start to the words, with programs that stand in
    /// for the recorder and whisper.
    #[cfg(unix)]
    #[test]
    fn a_recorder_ends_on_a_signal_and_a_failed_one_says_why() {
        let folder = Folder::new().unwrap();
        let file = folder.file();
        let spawn = |script: &str| {
            let mut command = shell(script, &file);
            command.stderr(Stdio::piped()).spawn().unwrap()
        };
        let mut ended = spawn("echo no such device >&2; exit 1");
        ended.wait().unwrap();
        assert_eq!(listen(ended, &file), Err("the recorder stopped: no such device".into()));
        // Told to stop before the test looks: it still finishes its file.
        let script = "trap 'head -c 5000 /dev/zero > {file}; exit' INT; echo > {file}; while :; \
                      do sleep 0.02; done";
        let mut child = spawn(script);
        while !file.exists() {
            std::thread::sleep(TICK);
        }
        stop(&mut child);
        assert_eq!(std::fs::metadata(&file).unwrap().len(), 5000);
    }
}
