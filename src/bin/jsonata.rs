use clap::{value_parser, Arg, ArgAction, Command};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use jsonata_rs::Expression;

#[derive(Debug)]
struct Opt {
    ast: bool,
    expr_file: Option<PathBuf>,
    input_file: Option<PathBuf>,
    expr: Option<String>,
    input: Option<String>,
}

impl Opt {
    fn parse() -> Self {
        let mut matches = Command::new("jsonata")
            .author(env!("CARGO_PKG_AUTHORS"))
            .version(env!("CARGO_PKG_VERSION"))
            .about("A command line JSON processor using JSONata")
            .arg(
                Arg::new("ast")
                    .short('a')
                    .long("ast")
                    .action(ArgAction::SetTrue)
                    .help("Parse the given expression, print the AST and exit"),
            )
            .arg(
                Arg::new("expr_file")
                    .short('e')
                    .long("expr-file")
                    .value_name("EXPR_FILE")
                    .value_parser(value_parser!(PathBuf))
                    .help("File containing the JSONata expression to evaluate (overrides expr on command line)"),
            )
            .arg(
                Arg::new("input_file")
                    .short('i')
                    .long("input-file")
                    .value_name("INPUT_FILE")
                    .value_parser(value_parser!(PathBuf))
                    .help("Input JSON file (if not specified, STDIN)"),
            )
            .arg(
                Arg::new("expr")
                    .value_name("EXPR")
                    .help("JSONata expression to evaluate"),
            )
            .arg(
                Arg::new("input")
                    .value_name("INPUT")
                    .help("JSON input"),
            )
            .get_matches();

        Self {
            ast: matches.get_flag("ast"),
            expr_file: matches.remove_one("expr_file"),
            input_file: matches.remove_one("input_file"),
            expr: matches.remove_one("expr"),
            input: matches.remove_one("input"),
        }
    }
}

fn run(opt: Opt, out: &mut impl Write) -> Result<(), String> {
    let expr = match opt.expr_file {
        Some(expr_file) => {
            let expr = std::fs::read(expr_file)
                .map_err(|e| format!("Could not read expression input file: {e}"))?;
            String::from_utf8_lossy(&expr).to_string()
        }
        None => opt
            .expr
            .ok_or_else(|| "No JSONata expression provided".to_string())?,
    };

    let expression = Expression::parse(&expr).map_err(|e| e.to_string())?;
    if opt.ast {
        writeln!(out, "{}", expression.format_ast())
            .map_err(|e| format!("Could not write output: {e}"))?;
        out.flush()
            .map_err(|e| format!("Could not flush output: {e}"))?;
        return Ok(());
    }

    match opt.input_file {
        Some(input_file) => {
            let file = std::fs::File::open(input_file)
                .map_err(|e| format!("Could not open the JSON input file: {e}"))?;
            expression
                .evaluate_reader_pretty(file, &mut *out)
                .map_err(|e| {
                    let _ = out.flush();
                    e.to_string()
                })?;
            out.write_all(b"\n")
                .map_err(|e| format!("Could not write output: {e}"))?;
            out.flush()
                .map_err(|e| format!("Could not flush output: {e}"))?;
        }
        None => {
            let input = opt.input.unwrap_or_else(|| "{}".to_string());
            let result = expression
                .evaluate_json_pretty(&input)
                .map_err(|e| e.to_string())?;
            writeln!(out, "{}", result.unwrap_or_default())
                .map_err(|e| format!("Could not write output: {e}"))?;
            out.flush()
                .map_err(|e| format!("Could not flush output: {e}"))?;
        }
    }
    Ok(())
}

#[expect(
    clippy::print_stderr,
    reason = "CLI reports diagnostics to stderr before returning a non-zero exit code"
)]
fn main() -> ExitCode {
    let opt = Opt::parse();
    let stdout = std::io::stdout();
    let mut out = BufWriter::with_capacity(256 * 1024, stdout.lock());
    match run(opt, &mut out) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FailWriter {
        fail_write: bool,
        fail_flush: bool,
    }

    impl Write for FailWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.fail_write {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "write failed",
                ))
            } else {
                Ok(buf.len())
            }
        }

        fn flush(&mut self) -> std::io::Result<()> {
            if self.fail_flush {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "flush failed",
                ))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn run_propagates_file_eval_write_and_flush_errors() {
        let mut buf = Vec::new();
        let err = run(
            Opt {
                ast: false,
                expr_file: None,
                input_file: Some(PathBuf::from("/nonexistent/jsonata_missing_input.json")),
                expr: Some("a".to_string()),
                input: None,
            },
            &mut buf,
        )
        .unwrap_err();
        assert!(err.contains("Could not open the JSON input file"));
        assert!(buf.is_empty());

        let dir = std::env::temp_dir();
        let path = dir.join(format!("jsonata_bin_unit_{}.json", std::process::id()));
        std::fs::write(&path, r#"{"a":1}"#).unwrap();

        let mut fail_write = FailWriter {
            fail_write: true,
            fail_flush: false,
        };
        assert!(run(
            Opt {
                ast: false,
                expr_file: None,
                input_file: Some(path.clone()),
                expr: Some("a".to_string()),
                input: None,
            },
            &mut fail_write,
        )
        .is_err());

        let mut fail_flush = FailWriter {
            fail_write: false,
            fail_flush: true,
        };
        assert!(run(
            Opt {
                ast: false,
                expr_file: None,
                input_file: Some(path.clone()),
                expr: Some("a".to_string()),
                input: None,
            },
            &mut fail_flush,
        )
        .is_err());

        let mut fail_inline_flush = FailWriter {
            fail_write: false,
            fail_flush: true,
        };
        assert!(run(
            Opt {
                ast: false,
                expr_file: None,
                input_file: None,
                expr: Some("1 + 1".to_string()),
                input: None,
            },
            &mut fail_inline_flush,
        )
        .is_err());

        let mut fail_ast_flush = FailWriter {
            fail_write: false,
            fail_flush: true,
        };
        assert!(run(
            Opt {
                ast: true,
                expr_file: None,
                input_file: None,
                expr: Some("1 + 1".to_string()),
                input: None,
            },
            &mut fail_ast_flush,
        )
        .is_err());

        let _ = std::fs::remove_file(&path);
    }
}
