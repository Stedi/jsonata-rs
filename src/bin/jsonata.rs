use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use bumpalo::Bump;
use jsonata_rs::JsonAta;

const USAGE: &str = "\
A command line JSON processor using JSONata

Usage: jsonata [OPTIONS] [EXPR] [INPUT]

Arguments:
  [EXPR]   JSONata expression to evaluate
  [INPUT]  JSON input

Options:
  -a, --ast                      Parse the given expression, print the AST and exit
  -e, --expr-file <EXPR_FILE>    File containing the JSONata expression to evaluate
  -i, --input-file <INPUT_FILE>  Input JSON file
  -h, --help                     Print help
  -V, --version                  Print version";

#[derive(Debug, Default, PartialEq, Eq)]
struct Opt {
    ast: bool,
    expr_file: Option<PathBuf>,
    input_file: Option<PathBuf>,
    expr: Option<String>,
    input: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Run(Opt),
    Help,
    Version,
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Action, String> {
    let mut opt = Opt::default();
    let mut iter = args.into_iter();
    let mut positional_only = false;

    while let Some(arg) = iter.next() {
        if !positional_only {
            if let Some(flag) = arg.to_str() {
                match flag {
                    "--" => {
                        positional_only = true;
                        continue;
                    }
                    "-h" | "--help" => return Ok(Action::Help),
                    "-V" | "--version" => return Ok(Action::Version),
                    "-a" | "--ast" => {
                        opt.ast = true;
                        continue;
                    }
                    "-e" | "--expr-file" => {
                        let path = iter
                            .next()
                            .ok_or_else(|| format!("a value is required for '{flag}'"))?;
                        opt.expr_file = Some(PathBuf::from(path));
                        continue;
                    }
                    "-i" | "--input-file" => {
                        let path = iter
                            .next()
                            .ok_or_else(|| format!("a value is required for '{flag}'"))?;
                        opt.input_file = Some(PathBuf::from(path));
                        continue;
                    }
                    _ => {
                        if let Some(path) = flag.strip_prefix("--expr-file=") {
                            opt.expr_file = Some(PathBuf::from(path));
                            continue;
                        }
                        if let Some(path) = flag.strip_prefix("--input-file=") {
                            opt.input_file = Some(PathBuf::from(path));
                            continue;
                        }
                        if flag.starts_with('-') && flag.len() > 1 {
                            return Err(format!("unexpected argument '{flag}'"));
                        }
                    }
                }
            }
        }

        let value = arg
            .into_string()
            .map_err(|_| "positional argument is not valid UTF-8".to_string())?;
        if opt.expr.is_none() {
            opt.expr = Some(value);
        } else if opt.input.is_none() {
            opt.input = Some(value);
        } else {
            return Err(format!("unexpected argument '{value}'"));
        }
    }

    Ok(Action::Run(opt))
}

fn main() -> ExitCode {
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();

    let opt = match parse_args(std::env::args_os().skip(1)) {
        Ok(Action::Run(opt)) => opt,
        Ok(Action::Help) => {
            let _ = writeln!(stdout, "{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(Action::Version) => {
            let _ = writeln!(
                stdout,
                "{} {}",
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION")
            );
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            let _ = writeln!(stderr, "error: {err}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    let expr = match opt.expr_file {
        Some(expr_file) => match std::fs::read(&expr_file) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(err) => {
                let _ = writeln!(stderr, "Could not read expression input file: {err}");
                return ExitCode::FAILURE;
            }
        },
        None => match opt.expr {
            Some(expr) => expr,
            None => {
                let _ = writeln!(stderr, "No JSONata expression provided");
                return ExitCode::FAILURE;
            }
        },
    };

    let arena = Bump::new();
    match JsonAta::new(&expr, &arena) {
        Ok(jsonata) => {
            if opt.ast {
                let _ = writeln!(stdout, "{:#?}", jsonata.ast());
                return ExitCode::SUCCESS;
            }

            let input = match opt.input_file {
                Some(input_file) => match std::fs::read_to_string(&input_file) {
                    Ok(content) => content,
                    Err(err) => {
                        let _ = writeln!(stderr, "Could not read the JSON input file: {err}");
                        return ExitCode::FAILURE;
                    }
                },
                None => opt.input.unwrap_or_else(|| "{}".to_string()),
            };

            match jsonata.evaluate(Some(&input), None) {
                Ok(result) => {
                    let _ = writeln!(stdout, "{}", result.serialize(true));
                }
                Err(error) => {
                    let _ = writeln!(stdout, "{error}");
                }
            }
        }
        Err(error) => {
            let _ = writeln!(stdout, "{error}");
        }
    }

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Action, String> {
        parse_args(args.iter().map(OsString::from))
    }

    #[test]
    fn parses_flags_and_positionals() {
        let action = parse(&["-a", "-e", "query.jsonata", "-i", "data.json"]).unwrap();
        assert_eq!(
            action,
            Action::Run(Opt {
                ast: true,
                expr_file: Some(PathBuf::from("query.jsonata")),
                input_file: Some(PathBuf::from("data.json")),
                expr: None,
                input: None,
            })
        );

        let action = parse(&[
            "--ast",
            "--expr-file=q.jsonata",
            "--input-file=d.json",
            "1 + 2",
            "{}",
        ])
        .unwrap();
        assert_eq!(
            action,
            Action::Run(Opt {
                ast: true,
                expr_file: Some(PathBuf::from("q.jsonata")),
                input_file: Some(PathBuf::from("d.json")),
                expr: Some("1 + 2".to_string()),
                input: Some("{}".to_string()),
            })
        );
    }

    #[test]
    fn handles_help_version_and_double_dash() {
        assert_eq!(parse(&["-h"]), Ok(Action::Help));
        assert_eq!(parse(&["--help"]), Ok(Action::Help));
        assert_eq!(parse(&["-V"]), Ok(Action::Version));
        assert_eq!(parse(&["--version"]), Ok(Action::Version));
        assert_eq!(
            parse(&["--", "-1 + 2"]),
            Ok(Action::Run(Opt {
                expr: Some("-1 + 2".to_string()),
                ..Opt::default()
            }))
        );
        assert_eq!(
            parse(&["-"]),
            Ok(Action::Run(Opt {
                expr: Some("-".to_string()),
                ..Opt::default()
            }))
        );
    }

    #[test]
    fn rejects_unknown_and_missing_values() {
        assert!(parse(&["--unknown"]).is_err());
        assert!(parse(&["-e"]).is_err());
        assert!(parse(&["--input-file"]).is_err());
        assert!(parse(&["a", "b", "c"]).is_err());
    }
}
