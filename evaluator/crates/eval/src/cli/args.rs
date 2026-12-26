//! The options of `nix-instantiate --eval`, and those of this program.

use std::collections::{BTreeMap, VecDeque};

use nixeval::builtins::messages::{self, Level};
use nixeval::check::CheckMode;

use crate::cli::settings::{Kind, Settings, kind_of, number};

pub const USAGE: &str = "usage: nixeval --eval [OPTION...] [FILE...]
       nixeval --eval [OPTION...] -E EXPRESSION...
       nixeval --find-file [-I ENTRY]... NAME...
       nixeval eval [OPTION...] FILE | FLAKE#ATTRIBUTE | -E EXPRESSION

Evaluates files or expressions as nix-instantiate of Nix 2.36.0 does, and writes nothing to a store.
A FILE can be '-' for the standard input, or '<name>'. The default is ./default.nix.

  -E, --expr               the arguments are expressions
  -A, --attr PATH          select an attribute, such as a.b or a.\"b.c\" or list.0; more than one is allowed
  --arg NAME EXPRESSION    an argument for a function at the top and on the way to PATH
  --argstr NAME STRING, --arg-from-file NAME FILE, --arg-from-stdin NAME
  -I, --include [NAME=]PATH
                           an entry of the search path, before those of $NIX_PATH
  --strict                 evaluate all parts of the value
  --json, --xml, --raw     the form of the output
  --no-location            no positions in XML
  --show-trace             all traces of an error
  --read-write-mode        allow writes to the store
  --option NAME VALUE      a setting of Nix, also as --NAME VALUE, --NAME or --no-NAME

Only here:
  --check cached|helpers|import|all|off
                           find the errors of a file on other threads if no earlier run did (the default), on other
                           threads, at its import, or not at all
  --no-late                make all code of a file at once
  --stats                  counters on the standard error output

'nixeval eval' is as 'iets eval': the evaluation is pure, and --json implies --strict. Its other options:
  -f, --file FILE          the same as FILE
  --impure                 allow an expression to read the clock, the environment and all files
";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Task {
    Eval,
    Parse,
    FindFile,
    /// Without `--eval`, nix-instantiate writes derivations.
    Instantiate,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Format {
    Nix,
    Json,
    Raw,
    Xml,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum AutoArg {
    Expression(Vec<u8>),
    Text(Vec<u8>),
    File(Vec<u8>),
    Stdin,
}

#[derive(Debug)]
pub struct Command {
    pub task: Task,
    pub format: Format,
    pub strict: bool,
    pub location: bool,
    pub from_stdin: bool,
    /// The command is `eval`, as in iets, and an input can be an attribute of a flake.
    pub is_eval: bool,
    /// `inputs` has expressions, not files.
    pub from_args: bool,
    pub inputs: Vec<Vec<u8>>,
    pub attributes: Vec<Vec<u8>>,
    pub auto_args: BTreeMap<Vec<u8>, AutoArg>,
    pub include: Vec<Vec<u8>>,
    pub settings: Settings,
    /// See `Options::read_only`.
    pub read_only: bool,
    pub eval_store: Option<String>,
    pub stats: bool,
    pub late: bool,
    pub check: Option<CheckMode>,
    /// How many threads evaluate, if the command says it.
    pub workers: Option<u32>,
}

/// Why there is no command to run.
#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    Help,
    Version,
    /// A wrong command line or setting.
    Usage(String),
    /// Another error.
    Failure(String),
}

type Parsed<T> = Result<T, Stop>;

fn wrong<T>(text: String) -> Parsed<T> {
    Err(Stop::Usage(text))
}

fn check_log_format(format: &str) -> Parsed<()> {
    match format {
        "raw" | "raw-with-logs" | "internal-json" | "bar" | "bar-with-logs" => Ok(()),
        _ => Err(Stop::Failure(format!("option 'log-format' has an invalid value '{format}'"))),
    }
}

struct Reader {
    left: VecDeque<Vec<u8>>,
    command: Command,
    read_write: bool,
    /// `--find-file` is stronger than the other tasks, in any order.
    find_file: bool,
}

pub fn read(args: Vec<Vec<u8>>, settings: Settings) -> Parsed<Command> {
    let command = Command {
        task: Task::Instantiate,
        format: Format::Nix,
        strict: false,
        location: true,
        from_stdin: false,
        is_eval: false,
        from_args: false,
        inputs: Vec::new(),
        attributes: Vec::new(),
        auto_args: BTreeMap::new(),
        include: Vec::new(),
        settings,
        eval_store: None,
        read_only: false,
        stats: false,
        late: true,
        check: None,
        workers: None,
    };
    let mut reader = Reader { left: args.into(), command, read_write: false, find_file: false };
    if reader.left.front().is_some_and(|first| first == b"eval") {
        reader.left.pop_front();
        reader.start_eval()?;
    }
    reader.read()?;
    reader.command.settings.warn_of_unknown();
    let Reader { mut command, read_write, find_file, .. } = reader;
    command.read_only |= !read_write && !command.is_eval && command.task != Task::Instantiate;
    if find_file {
        command.task = Task::FindFile;
    }
    if command.is_eval {
        command.strict |= command.format == Format::Json;
        if command.inputs.is_empty() {
            return wrong("nothing to evaluate: give -E EXPRESSION or a FILE".to_string());
        }
    }
    if command.inputs.is_empty() && !command.from_stdin && !command.from_args && command.task != Task::FindFile {
        command.inputs.push(b"./default.nix".to_vec());
    }
    Ok(command)
}

impl Reader {
    fn start_eval(&mut self) -> Parsed<()> {
        self.command.is_eval = true;
        self.command.task = Task::Eval;
        self.set("pure-eval", "true")?;
        self.set("extra-experimental-features", "nix-command flakes")
    }

    fn read(&mut self) -> Parsed<()> {
        while let Some(mut arg) = self.left.pop_front() {
            if arg.first() != Some(&b'-') {
                self.command.inputs.push(arg);
                continue;
            }
            self.split_short(&mut arg);
            let flag = String::from_utf8_lossy(&arg).into_owned();
            if flag == "--" {
                return self.read_inputs();
            }
            if !(self.iets_flag(&flag)?
                || self.own_flag(&flag)?
                || self.common_flag(&flag)?
                || self.eval_flag(&flag)?)
            {
                return wrong(format!("unrecognised flag '{flag}'"));
            }
        }
        Ok(())
    }

    /// After `--`, nix-instantiate still knows its own flags, but they cannot have a value.
    fn read_inputs(&mut self) -> Parsed<()> {
        for arg in std::mem::take(&mut self.left) {
            let flag = String::from_utf8_lossy(&arg).into_owned();
            if !flag.starts_with('-') {
                self.command.inputs.push(arg);
            } else if !self.eval_flag(&flag)? {
                return wrong(format!("unexpected argument '{flag}'"));
            }
        }
        Ok(())
    }

    /// `-qlf` is `-q -l -f`, and `-j3` is `-j 3`.
    fn split_short(&mut self, arg: &mut Vec<u8>) {
        if arg.len() <= 2 || !arg[1].is_ascii_alphabetic() {
            return;
        }
        let rest = arg.split_off(2);
        let letters = rest.iter().take_while(|c| c.is_ascii_alphabetic()).count();
        if letters < rest.len() {
            self.left.push_front(rest[letters..].to_vec());
        }
        for &letter in rest[..letters].iter().rev() {
            self.left.push_front(vec![b'-', letter]);
        }
    }

    /// The values of a flag that takes `count` of them.
    fn values<const COUNT: usize>(&mut self, flag: &str) -> Parsed<[Vec<u8>; COUNT]> {
        let given = self.left.len();
        if given < COUNT {
            return wrong(format!("flag '{flag}' requires {COUNT} argument(s), but only {given} were given"));
        }
        Ok(std::array::from_fn(|_| self.left.pop_front().expect("a value")))
    }

    fn value(&mut self, flag: &str) -> Parsed<Vec<u8>> {
        self.values::<1>(flag).map(|[value]| value)
    }

    /// The value of a flag that only the commands with the old names have. The text of the error is another one.
    fn old_value(&mut self, flag: &str) -> Parsed<Vec<u8>> {
        self.left.pop_front().map_or(wrong(format!("'{flag}' requires an argument")), Ok)
    }

    fn text(&mut self, flag: &str) -> Parsed<String> {
        self.value(flag).map(|value| String::from_utf8_lossy(&value).into_owned())
    }

    /// Flags of `iets eval` that nix-instantiate does not have, or has with another meaning.
    fn iets_flag(&mut self, flag: &str) -> Parsed<bool> {
        if !self.command.is_eval {
            return Ok(false);
        }
        match flag {
            "-E" | "--expr" | "-f" | "--file" => {
                self.command.from_args = matches!(flag, "-E" | "--expr");
                self.command.inputs = vec![self.value(flag)?];
            }
            // There is no cache.
            "--no-cache" | "--no-ir-cache" | "--no-tracing-cache" => {}
            "--workers" => {
                let text = self.text(flag)?;
                match text.parse() {
                    Ok(count) if count > 0 => self.command.workers = Some(count),
                    _ => return wrong(format!("'--workers' needs a number above 0, not '{text}'")),
                }
            }
            "--cache-dir" => drop(self.value(flag)?),
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Flags that Nix does not have.
    fn own_flag(&mut self, flag: &str) -> Parsed<bool> {
        match flag {
            "--stats" => self.command.stats = true,
            "--no-late" => self.command.late = false,
            "--check" => {
                self.command.check = match &*self.text(flag)? {
                    "off" => Some(CheckMode::Off),
                    "helpers" => Some(CheckMode::Helpers),
                    "cached" => Some(CheckMode::Cached),
                    "import" => Some(CheckMode::Import),
                    "all" => Some(CheckMode::All),
                    mode => return wrong(format!("unknown mode '{mode}' for --check")),
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Flags of all programs of Nix, and those that change a setting.
    fn common_flag(&mut self, flag: &str) -> Parsed<bool> {
        match flag {
            "-v" | "--verbose" => messages::show_more(),
            "--quiet" => messages::show_less(),
            "--debug" => messages::set_level(Level::Debug),
            "-Q" | "--no-build-output" | "-K" | "-k" | "--no-gc-warning" => {}
            "--readonly-mode" | "--read-only" => self.command.read_only = true,
            "--eval-store" => self.command.eval_store = Some(self.text(flag)?),
            "--log-format" => check_log_format(&self.text(flag)?)?,
            "-j" => {
                let value = self.text(flag)?;
                self.set("max-jobs", &value)?;
            }
            "--cores" | "--max-silent-time" | "--timeout" => {
                let value = number(&self.text(flag)?).map_err(Stop::Usage)?;
                self.set(&flag[2..], &value.to_string())?;
            }
            "--override-flake" => drop(self.values::<2>(flag)?),
            "-I" | "--include" => {
                let entry = self.value(flag)?;
                self.command.include.push(entry);
            }
            "--impure" => self.command.settings.pure = false,
            "--option" => {
                let [name, value] = self.values(flag)?.map(|value| String::from_utf8_lossy(&value).into_owned());
                if let Err(problem) = self.command.settings.set(&name, &value) {
                    self.command.settings.report(problem, name);
                }
            }
            "--arg" => self.auto_arg(flag, AutoArg::Expression)?,
            "--argstr" => self.auto_arg(flag, AutoArg::Text)?,
            "--arg-from-file" => self.auto_arg(flag, AutoArg::File)?,
            "--arg-from-stdin" => {
                let name = self.value(flag)?;
                self.command.auto_args.insert(name, AutoArg::Stdin);
            }
            _ => return self.setting_flag(flag),
        }
        Ok(true)
    }

    fn auto_arg(&mut self, flag: &str, make: fn(Vec<u8>) -> AutoArg) -> Parsed<()> {
        let [name, value] = self.values(flag)?;
        self.command.auto_args.insert(name, make(value));
        Ok(())
    }

    fn setting_flag(&mut self, flag: &str) -> Parsed<bool> {
        let Some(name) = flag.strip_prefix("--") else { return Ok(false) };
        let (name, value) = match (kind_of(name), name.strip_prefix("no-")) {
            (Some(Kind::Switch), _) => (name, "true".to_string()),
            (Some(_), _) => (name, self.text(flag)?),
            (None, Some(name)) if kind_of(name) == Some(Kind::Switch) => (name, "false".to_string()),
            _ => return Ok(false),
        };
        self.set(name, &value).map(|()| true)
    }

    fn set(&mut self, name: &str, value: &str) -> Parsed<()> {
        self.command.settings.set(name, value).map_err(|problem| Stop::Usage(problem.text(name)))
    }

    /// Flags of nix-instantiate.
    fn eval_flag(&mut self, flag: &str) -> Parsed<bool> {
        let command = &mut self.command;
        match flag {
            "--help" => return Err(Stop::Help),
            "--version" => return Err(Stop::Version),
            "-" => command.from_stdin = true,
            "-E" | "--expr" => command.from_args = true,
            "--eval" | "--eval-only" if command.task == Task::Parse => {}
            "--eval" | "--eval-only" => command.task = Task::Eval,
            "--parse" | "--parse-only" => command.task = Task::Parse,
            "--find-file" => self.find_file = true,
            "--strict" => command.strict = true,
            "--json" => command.format = Format::Json,
            "--raw" => command.format = Format::Raw,
            "--xml" => command.format = Format::Xml,
            "--no-location" => command.location = false,
            "--read-write-mode" => self.read_write = true,
            "--dry-run" => command.read_only = true,
            "--indirect" => {}
            "-A" | "--attr" => {
                let path = self.old_value(flag)?;
                self.command.attributes.push(path);
            }
            "--add-root" => drop(self.old_value(flag)?),
            _ => return Ok(false),
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> Parsed<Command> {
        read(args.iter().map(|arg| arg.as_bytes().to_vec()).collect(), Settings::default())
    }

    fn problem(args: &[&str]) -> String {
        match parsed(args) {
            Err(Stop::Usage(text)) => text,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn short_flags_can_share_a_dash() {
        let command = parsed(&["-EI", "a=b", "-j3", "1"]).unwrap();
        assert!(command.from_args);
        assert_eq!((command.include, command.inputs), (vec![b"a=b".to_vec()], vec![b"1".to_vec()]));
        // Nix takes the letter for another flag, and then for the value.
        assert_eq!(parsed(&["-Ax"]).unwrap().attributes, [b"-x"]);
    }

    #[test]
    fn wrong_command_lines() {
        assert_eq!(problem(&["--foo"]), "unrecognised flag '--foo'");
        assert_eq!(problem(&["-A"]), "'-A' requires an argument");
        assert_eq!(problem(&["--arg", "x"]), "flag '--arg' requires 2 argument(s), but only 1 were given");
        assert_eq!(problem(&["--cores", "x"]), "invalid unit specifier 'X'");
    }

    #[test]
    fn settings_are_flags() {
        let command = parsed(&["--show-trace", "--pure-eval", "--no-pure-eval", "--eval"]).unwrap();
        assert!(command.settings.show_trace && !command.settings.pure);
        assert_eq!(command.inputs, [b"./default.nix"]);
        assert_eq!(command.task, Task::Eval);
    }

    #[test]
    fn the_command_of_iets() {
        let command = parsed(&["eval", "--json", "-E", "1", "--workers", "4"]).unwrap();
        assert!(command.from_args && command.strict && command.settings.pure);
        assert_eq!((command.task, command.inputs, command.workers), (Task::Eval, vec![b"1".to_vec()], Some(4)));
        let command = parsed(&["eval", "--impure", "-f", "a.nix", "-A", "b"]).unwrap();
        assert!(!command.from_args && !command.strict && !command.settings.pure);
        assert_eq!((command.inputs, command.attributes), (vec![b"a.nix".to_vec()], vec![b"b".to_vec()]));
        assert_eq!(problem(&["eval"]), "nothing to evaluate: give -E EXPRESSION or a FILE");
        assert_eq!(problem(&["eval", "--workers", "0"]), "'--workers' needs a number above 0, not '0'");
        assert_eq!(problem(&["--workers", "4"]), "unrecognised flag '--workers'");
    }

    #[test]
    fn after_two_dashes_a_flag_has_no_value() {
        let command = parsed(&["--", "-E", "-", "1"]).unwrap();
        assert_eq!(command.inputs, [b"1"]);
        assert!(command.from_stdin && command.from_args);
        assert_eq!(problem(&["--", "-A", "x"]), "'-A' requires an argument");
        assert_eq!(problem(&["--", "--cores", "1"]), "unexpected argument '--cores'");
    }
}
