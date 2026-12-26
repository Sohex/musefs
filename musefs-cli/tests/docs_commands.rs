//! Every `musefs …` that the docs tell people to run is one that musefs accepts. What it
//! then does, and how long that takes, is for `musefs/tests/{at_size,cli_process}.rs`.

mod common;

use std::path::{Path, PathBuf};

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
/// between two commands; that is all the docs use. `None` if a quote does not end.
fn commands(line: &str) -> Option<Vec<Vec<String>>> {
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
    quote.is_none().then_some(commands)
}

#[test]
fn a_quote_has_to_end() {
    let quoted = commands("musefs a 'b \"c' \"d 'e\" && ls # it's").unwrap();
    assert_eq!(quoted[0], ["musefs", "a", "b \"c", "d 'e"]);
    for open in ["musefs 'a b", "musefs \"a 'b'", "musefs a'"] {
        assert!(commands(open).is_none(), "{open}");
    }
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
                // The other blocks have output, or files.
                in_block = line == "```bash";
            } else if in_block {
                let Some(commands) = commands(line) else {
                    wrong.push(format!("{}: {line}\na quote does not end", file.display()));
                    continue;
                };
                for words in commands {
                    let is_set = |word: &&String| word.contains('=') || *word == "sudo";
                    let words: Vec<&String> = words.iter().skip_while(is_set).collect();
                    let name = words.first().and_then(|word| word.rsplit('/').next());
                    if name != Some("musefs") {
                        continue;
                    }
                    checked += 1;
                    if let Err(e) = common::parse_from::<Cli>(words) {
                        wrong.push(format!("{}: {line}\n{e}", file.display()));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(checked > 20, "only {checked} commands found");
}
