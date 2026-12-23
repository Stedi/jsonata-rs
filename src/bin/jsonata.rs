use clap::{value_parser, Arg, ArgAction, Command};
use std::path::PathBuf;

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

#[expect(clippy::print_stdout, reason = "CLI writes formatted output to stdout")]
fn main() {
    let opt = Opt::parse();

    let expr = match opt.expr_file {
        Some(expr_file) => {
            let expr = std::fs::read(expr_file).expect("Could not read expression input file");
            String::from_utf8_lossy(&expr).to_string()
        }
        None => opt.expr.expect("No JSONata expression provided"),
    };

    match Expression::parse(&expr) {
        Ok(expression) => {
            if opt.ast {
                println!("{}", expression.format_ast());
                return;
            }

            let input = match opt.input_file {
                Some(input_file) => {
                    std::fs::read_to_string(input_file).expect("Could not read the JSON input file")
                }
                None => opt.input.unwrap_or_else(|| "{}".to_string()),
            };

            match expression.evaluate_json_pretty(&input) {
                Ok(result) => println!("{}", result.unwrap_or_default()),
                Err(error) => println!("{error}"),
            }
        }
        Err(error) => println!("{error}"),
    }
}
