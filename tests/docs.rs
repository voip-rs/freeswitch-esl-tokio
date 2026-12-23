//! What the Markdown shows beside Rust, which doctests compile: the YAML blocks load and render
//! as printed, and every cargo target a command names exists.

use freeswitch_esl_tokio::{
    BlockParse, DialStringCarrier, DialStringTarget, FreeswitchVersion, Originate, Variables,
};
use serde::Deserialize;
use std::path::{Path, PathBuf};

const LOOPBACK_DOC: &str = include_str!("../docs/originate-loopback-yaml.md");
const CONFIG_GUIDE: &str = include_str!("../docs/guide/config.md");
const BLOCK_PARSE: BlockParse = BlockParse::PairSplitCleans;

/// Each fenced block as its info string and text.
fn fenced(markdown: &str) -> Vec<(&str, String)> {
    let mut blocks = Vec::new();
    let mut lines = markdown.lines();
    while let Some(line) = lines.next() {
        if let Some(info) = line.strip_prefix("```") {
            let text = lines
                .by_ref()
                .take_while(|line| !line.starts_with("```"))
                .map(|line| format!("{line}\n"))
                .collect();
            blocks.push((info, text));
        }
    }
    blocks
}

/// Every originate the page shows is one of the example files, and the block after it is its
/// wire string.
#[test]
fn loopback_page_quotes_the_example_files() {
    let files = [
        include_str!("../examples/originate_loopback.yaml"),
        include_str!("../examples/originate_loopback_scoped_vars.yaml"),
        include_str!("../examples/originate_loopback_bowout.yaml"),
    ];
    let blocks = fenced(LOOPBACK_DOC);
    let quoted: Vec<_> = blocks
        .windows(2)
        .filter(|pair| {
            pair[0].0 == "yaml"
                && pair[0]
                    .1
                    .starts_with("endpoint:")
        })
        .collect();
    assert_eq!(quoted.len(), files.len());
    for (pair, file) in quoted
        .iter()
        .zip(files)
    {
        let shown: Originate = yaml_serde::from_str(&pair[0].1).unwrap();
        assert_eq!(shown, yaml_serde::from_str(file).unwrap(), "{}", pair[0].1);
        assert_eq!(
            shown.render(BLOCK_PARSE),
            pair[1]
                .1
                .trim_end()
        );
    }
}

#[derive(Deserialize)]
struct VariablesKey {
    variables: Variables,
}

/// A `# -> ` line under a `variables:` block is what that block renders to.
#[test]
fn loopback_page_variables_render_as_commented() {
    let target = DialStringTarget::new(DialStringCarrier::EslApi, BLOCK_PARSE);
    let mut checked = 0;
    for (_, text) in fenced(LOOPBACK_DOC)
        .iter()
        .filter(|(info, text)| *info == "yaml" && text.starts_with("variables:"))
    {
        let (_, wire) = text
            .split_once("# -> ")
            .unwrap_or_else(|| panic!("no wire form under:\n{text}"));
        let shown: VariablesKey = yaml_serde::from_str(text).unwrap();
        assert_eq!(
            shown
                .variables
                .render(target),
            wire.trim_end(),
            "{text}"
        );
        checked += 1;
    }
    assert!(checked > 0);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SwitchKeys {
    freeswitch_version: FreeswitchVersion,
    block_parse: BlockParse,
}

#[test]
fn config_guide_yaml_loads() {
    let blocks = fenced(CONFIG_GUIDE);
    let yaml: Vec<_> = blocks
        .iter()
        .filter(|(info, _)| *info == "yaml")
        .collect();
    let [(_, originate), (_, switch)] = yaml[..] else {
        panic!("expected an originate and a version block, got {yaml:?}");
    };
    yaml_serde::from_str::<Originate>(originate).unwrap();
    let switch: SwitchKeys = yaml_serde::from_str(switch).unwrap();
    // The page gives the override because the crate vouches for no -dev build.
    assert!(BlockParse::for_version(&switch.freeswitch_version).is_err());
    assert_eq!(switch.block_parse, BLOCK_PARSE);
}

fn markdown_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
        let path = entry
            .unwrap()
            .path();
        if path
            .extension()
            .is_some_and(|ext| ext == "md")
        {
            found.push(path);
        } else if path.ends_with("guide") {
            markdown_files(&path, found);
        }
    }
}

#[test]
fn cargo_commands_name_real_targets() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in [root, &root.join("docs"), &root.join("examples")] {
        markdown_files(dir, &mut files);
    }
    let mut checked = 0;
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let words: Vec<_> = text
            .split(|c: char| c.is_whitespace() || c == '`')
            .collect();
        for pair in words.windows(2) {
            let dir = match pair[0] {
                "--example" => "examples",
                "--test" => "tests",
                _ => continue,
            };
            // A quoted glob selects several.
            if pair[1].contains('*') {
                continue;
            }
            let target = root
                .join(dir)
                .join(format!("{}.rs", pair[1]));
            assert!(
                target.is_file(),
                "{}: no {}",
                file.display(),
                target.display()
            );
            checked += 1;
        }
    }
    assert!(checked > 0);
}
