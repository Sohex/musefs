//! Every `musefs …` that the docs tell people to run is one that musefs accepts. What it
//! then does, and how long that takes, is for `musefs/tests/{at_size,cli_process}.rs`.

use std::path::{Path, PathBuf};

use clap::CommandFactory;
use musefs_cli::Cli;

fn pages(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            pages(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "md") {
            found.push(path);
        }
    }
}

/// The commands of a line of shell, as words. Knows quotes, comments, and what stands
/// between two commands; that is all the docs use.
fn commands(line: &str) -> Vec<Vec<String>> {
    let mut commands = vec![vec![]];
    let mut word: Option<String> = None;
    let mut quote = None;
    for c in line.chars() {
        match (quote, c) {
            (Some(open), _) if c == open => quote = None,
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, '#') if word.is_none() => break,
            (None, ' ' | '&' | '|' | ';') => {
                commands.last_mut().unwrap().extend(word.take());
                if c != ' ' {
                    commands.push(vec![]);
                }
            }
            _ => word.get_or_insert_default().push(c),
        }
    }
    commands.last_mut().unwrap().extend(word);
    commands
}

#[test]
fn every_command_in_the_docs_is_one_that_musefs_accepts() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = vec![root.join("README.md")];
    pages(&root.join("docs/src"), &mut files);
    let (mut checked, mut wrong) = (0, vec![]);
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap().replace("\\\n", " ");
        let mut in_block = false;
        for line in text.lines().map(str::trim) {
            if line.starts_with("```") {
                in_block = !in_block;
            } else if in_block {
                for words in commands(line) {
                    let is_set = |word: &&String| word.contains('=') || *word == "sudo";
                    let words: Vec<&String> = words.iter().skip_while(is_set).collect();
                    let known = |sub: &&String| {
                        let command = Cli::command();
                        command
                            .get_subcommands()
                            .any(|s| s.get_name() == sub.as_str())
                    };
                    let musefs = words
                        .first()
                        .is_some_and(|w| w.rsplit('/').next() == Some("musefs"));
                    if !musefs || !words.get(1).is_some_and(known) {
                        continue;
                    }
                    checked += 1;
                    if let Err(e) = Cli::command().try_get_matches_from(&words) {
                        wrong.push(format!("{}: {line}\n{e}", file.display()));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(checked > 20, "only {checked} commands found");
}
