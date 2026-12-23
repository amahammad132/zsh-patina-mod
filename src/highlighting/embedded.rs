//! Highlight literal program arguments without evaluating shell input.
use std::{fs, ops::Range, path::Path};

use anyhow::Result;
use rustc_hash::FxHashMap;
use syntect::{
    easy::ScopeRegionIterator,
    parsing::{ParseState, ScopeStack, SyntaxDefinition, SyntaxReference, SyntaxSet},
    util::LinesWithEndings,
};

use super::{
    Span, SpanStyle, StaticStyle, Theme,
    dynamic::{DynamicScope, DynamicToken, DynamicTokenGroup, DynamicType},
    resolve_static_style,
};
use crate::config::{EmbeddedConfig, EmbeddedRule};

pub(super) struct Embedded {
    syntaxes: SyntaxSet,
    rules: FxHashMap<String, EmbeddedRule>,
}

impl Embedded {
    pub fn load(config: &EmbeddedConfig) -> Option<Self> {
        if !config.enabled {
            return None;
        }
        let defaults: EmbeddedConfig =
            toml::from_str(include_str!("../../assets/embedded/defaults.toml"))
                .expect("invalid built-in embedded rules");
        let mut rules = FxHashMap::default();
        for rule in defaults.rules.iter().chain(&config.rules) {
            for name in &rule.commands {
                rules.insert(name.clone(), rule.clone());
            }
        }
        let mut syntaxes = syntect::dumps::from_uncompressed_data::<SyntaxSet>(include_bytes!(
            concat!(env!("OUT_DIR"), "/embedded.packdump")
        ))
        .expect("unable to load embedded syntaxes");
        if let Some(dir) = &config.syntax_dir {
            syntaxes = add_syntaxes(syntaxes, dir);
        }
        rules.retain(|name, rule| {
            let found = syntaxes.find_syntax_by_token(&rule.syntax).is_some();
            if !found {
                log::warn!("Unknown embedded syntax {:?} for {name}", rule.syntax);
            }
            found
        });
        Some(Self { syntaxes, rules })
    }

    pub fn highlight(
        &self,
        command: &str,
        groups: &[DynamicTokenGroup],
        theme: &Theme,
        mixins: &mut Vec<Span>,
        expired: impl Fn() -> bool,
    ) {
        // Nested commands can finish before their parent. Pair groups by byte
        // offset, never by the order in which their scopes were popped.
        let mut pending = FxHashMap::default();
        for group in groups {
            if group.dynamic_type != DynamicType::Callable {
                continue;
            }
            let [name] = group.tokens.as_slice() else {
                continue;
            };
            let name_text = &command[name.byte_range.clone()];
            if let Some(rule) = self.rules.get(name_text.rsplit('/').next().unwrap()) {
                pending.insert(name.byte_range.end, rule);
            }
        }
        if pending.is_empty() {
            return;
        }
        let mut args = groups
            .iter()
            .filter(|g| g.dynamic_type == DynamicType::Arguments)
            .peekable();
        while let Some(group) = args.next() {
            let Some(rule) = pending.remove(&group.tokens[0].byte_range.start) else {
                continue;
            };
            if expired() {
                return;
            }
            let mut tokens = group.tokens.iter().collect::<Vec<_>>();
            // The shell grammar starts a fresh arguments scope after "--".
            if let Some(next) = args.peek()
                && tokens.last().unwrap().byte_range.end == next.tokens[0].byte_range.start
            {
                tokens.extend(args.next().unwrap().tokens.iter());
            }
            let Some(syntax) = self.syntaxes.find_syntax_by_token(&rule.syntax) else {
                continue;
            };
            for range in select_programs(command, &tokens, rule) {
                if expired() {
                    return;
                }
                let start = command[..range.start].chars().count();
                let code = &command[range];
                let Ok(spans) = self.parse(code, start, syntax, theme, &expired) else {
                    continue;
                };
                // A program may happen to name a file. Keep only the syntax styles.
                let end = start + code.chars().count();
                mixins.retain(|s| s.end <= start || s.start >= end);
                mixins.extend(spans);
            }
        }
    }

    fn parse(
        &self,
        code: &str,
        mut offset: usize,
        syntax: &SyntaxReference,
        theme: &Theme,
        expired: &impl Fn() -> bool,
    ) -> Result<Vec<Span>> {
        let mut parser = ParseState::new(syntax);
        let mut stack = ScopeStack::new();
        let mut result = Vec::new();
        for line in LinesWithEndings::from(code) {
            if expired() {
                anyhow::bail!("embedded highlighting timed out");
            }
            let ops = parser.parse_line(line, &self.syntaxes)?;
            for (text, op) in ScopeRegionIterator::new(&ops, line) {
                stack.apply(op)?;
                if text.is_empty() {
                    continue;
                }
                let end = offset + text.chars().count();
                if let Some(style) = stack
                    .scopes
                    .iter()
                    .rev()
                    .find_map(|scope| resolve_embedded(&scope.build_string(), theme))
                {
                    result.push(Span {
                        start: offset,
                        end,
                        style: SpanStyle::Static(style),
                    });
                }
                offset = end;
            }
        }
        Ok(result)
    }
}

fn add_syntaxes(syntaxes: SyntaxSet, dir: &Path) -> SyntaxSet {
    let Ok(entries) = fs::read_dir(dir) else {
        return syntaxes;
    };
    let mut files: Vec<_> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "sublime-syntax") && p.is_file())
        .collect();
    if files.is_empty() {
        return syntaxes;
    }
    files.sort();
    let mut builder = syntaxes.into_builder();
    for path in files {
        let load = || -> Result<SyntaxDefinition> {
            let source = fs::read_to_string(&path)?;
            Ok(SyntaxDefinition::load_from_str(&source, true, None)?)
        };
        match load() {
            Ok(definition) => builder.add(definition),
            Err(e) => log::warn!("Ignoring syntax {}: {e}", path.display()),
        }
    }
    builder.build()
}

fn resolve_embedded(scope: &str, theme: &Theme) -> Option<StaticStyle> {
    resolve_static_style(scope, theme).or_else(|| {
        // Fall back to colors available in Patina's shell-oriented themes.
        let mut parts = scope.split('.');
        let fallback = match (parts.next()?, parts.next()) {
            ("variable" | "entity", _) => "variable.other.readwrite.shell",
            ("support", _) => "entity.name.function",
            ("keyword", _) => "keyword.control",
            ("constant", _) => "variable.parameter",
            ("meta", Some("brace")) | ("punctuation", Some("accessor" | "separator")) => {
                "punctuation.section"
            }
            ("invalid", _) => "dynamic.callable.missing",
            _ => return None,
        };
        resolve_static_style(fallback, theme)
    })
}

// Only split on whitespace outside quoted or escaped text. Option scopes
// include leading whitespace and are marked PoisonPill by the path highlighter.
fn words(command: &str, tokens: &[&DynamicToken]) -> Vec<Range<usize>> {
    let mut start = tokens[0].byte_range.start;
    let mut result = Vec::new();
    for t in tokens {
        if matches!(t.scope, DynamicScope::Arguments | DynamicScope::PoisonPill) {
            for (i, space) in command[t.byte_range.clone()].match_indices(char::is_whitespace) {
                let end = t.byte_range.start + i;
                if start < end {
                    result.push(start..end);
                }
                start = end + space.len();
            }
        }
    }
    let end = tokens.last().unwrap().byte_range.end;
    if start < end {
        result.push(start..end);
    }
    result
}

enum OptionAction {
    Exclude,
    Program(Option<usize>),
    File(bool),
    Suffix(bool),
    Skip(usize),
}

fn option_action(rule: &EmbeddedRule, word: &str) -> OptionAction {
    // The offset, when present, points at the first byte of an attached value.
    let classify = |flag: &str, offset: Option<usize>| {
        if rule.exclude_flags.iter().any(|f| f == flag) {
            return Some(OptionAction::Exclude);
        }
        if rule.flag.as_deref() == Some(flag) || rule.flags.iter().any(|f| f == flag) {
            return Some(OptionAction::Program(offset));
        }
        if rule.file_flags.iter().any(|f| f == flag) {
            return Some(OptionAction::File(offset.is_some()));
        }
        if rule.suffix_flags.iter().any(|f| f == flag) {
            return Some(OptionAction::Suffix(offset.is_some()));
        }
        let count = *rule.options.get(flag)?;
        (count > 0).then(|| OptionAction::Skip(count - usize::from(offset.is_some())))
    };

    if word.starts_with("--") {
        let (flag, offset) = word
            .split_once('=')
            .map_or((word, None), |(key, _)| (key, Some(key.len() + 1)));
        return classify(flag, offset).unwrap_or(OptionAction::Skip(0));
    }
    // In a cluster, the first option taking a value consumes the remainder.
    for (index, c) in word[1..].char_indices() {
        let end = 1 + index + c.len_utf8();
        if let Some(action) = classify(&format!("-{c}"), (end < word.len()).then_some(end)) {
            return action;
        }
    }
    OptionAction::Skip(0)
}

fn select_programs(
    command: &str,
    tokens: &[&DynamicToken],
    rule: &EmbeddedRule,
) -> Vec<Range<usize>> {
    let mut options = true;
    let mut position = 0;
    let mut positional = None;
    let mut explicit = false;
    let mut programs = Vec::new();
    let mut args = words(command, tokens).into_iter().peekable();
    while let Some(range) = args.next() {
        let word = &command[range.clone()];
        if options && word == "--" {
            options = false;
        } else if options && word.starts_with('-') && word != "-" {
            match option_action(rule, word) {
                OptionAction::Exclude => return Vec::new(),
                OptionAction::Program(offset) => {
                    // Even a non-literal -e consumes a program slot. A following
                    // filename must never be reinterpreted as the pattern.
                    explicit = true;
                    let value = match offset {
                        Some(i) => range.start + i..range.end,
                        None => match args.next() {
                            Some(value) => value,
                            None => break,
                        },
                    };
                    if let Some(code) = literal(tokens, value) {
                        programs.push(code);
                    }
                    if rule.flag.is_some() {
                        break;
                    }
                }
                OptionAction::File(attached) => {
                    explicit = true;
                    if !attached {
                        args.next();
                    }
                }
                OptionAction::Suffix(attached) => {
                    // BSD sed uses a separate empty backup suffix for in-place edits.
                    if !attached
                        && args
                            .peek()
                            .is_some_and(|r| matches!(&command[r.clone()], "''" | "\"\""))
                    {
                        args.next();
                    }
                }
                OptionAction::Skip(n) if n > 0 => {
                    args.nth(n - 1);
                }
                OptionAction::Skip(_) => (),
            }
        } else {
            position += 1;
            if rule.position == Some(position) {
                positional = literal(tokens, range);
                if rule.flags.is_empty() {
                    break;
                }
            }
            // After a script filename, interpreter flags are script arguments.
            if rule.position.is_none() {
                break;
            }
        }
    }
    if !explicit {
        programs.extend(positional);
    }
    programs
}

fn literal(tokens: &[&DynamicToken], word: Range<usize>) -> Option<Range<usize>> {
    use DynamicScope::*;
    let mut parts = tokens
        .iter()
        .filter(|t| t.byte_range.start >= word.start && t.byte_range.start < word.end);
    let begin = parts.next()?;
    if begin.scope != StringQuotedBegin || begin.byte_range.start != word.start {
        return None;
    }
    let mut end = word.end;
    for part in parts {
        match part.scope {
            // The shell parser emits separate tokens for expansions and escapes.
            // A literal regex anchor ($) or character class (\d) stays quoted text.
            StringQuotedSingle | StringQuotedDouble => (),
            StringQuotedEnd if part.byte_range.end == word.end => end = part.byte_range.start,
            _ => return None,
        }
    }
    (begin.byte_range.end < end).then_some(begin.byte_range.end..end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{Config, DynamicConfigType, HighlightingConfig},
        highlighting::{Highlighter, HighlightingRequest},
        theme::ThemeSource,
    };
    use figment::{
        Figment,
        providers::{Format, Serialized, Toml},
    };

    fn highlighter(config: &HighlightingConfig) -> Highlighter {
        Highlighter::new(config, String::new()).unwrap()
    }

    fn spans(h: &Highlighter, command: &str) -> Vec<Span> {
        h.highlight(command, &HighlightingRequest::default())
            .unwrap()
    }

    fn color<'a>(spans: &'a [Span], command: &str, at: &str) -> Option<&'a str> {
        let pos = command[..command.find(at).unwrap()].chars().count();
        spans.iter().find_map(|s| match &s.style {
            SpanStyle::Static(style) if (s.start..s.end).contains(&pos) => {
                style.foreground_color.as_deref()
            }
            _ => None,
        })
    }

    #[test]
    fn programs_and_options() {
        let h = highlighter(&HighlightingConfig::default());
        for (cmd, token, expected) in [
            ("jq '.foo'", ".foo", "yellow"),
            (
                "jq -cr '.foo | select(.age > 18)' data.json",
                "select",
                "cyan",
            ),
            ("jq --arg x 'a b' --argjson y '42' '.foo'", ".foo", "yellow"),
            ("jq --arg x \"$value\" '.foo'", ".foo", "yellow"),
            ("jq --indent=2 -Llib -- '.foo'", ".foo", "yellow"),
            ("sudo /usr/bin/jq \".foo\"", ".foo", "yellow"),
            ("jq '.foo", ".foo", "yellow"),
            ("jq \".foo", ".foo", "yellow"),
            ("jq '.é🐑 | keys'", "keys", "cyan"),
            ("jq '.foo |\nselect(.v)'", "select", "cyan"),
            ("awk -F: -v x=2 '{print $1}'", "print", "blue"),
            ("mawk -F ' ' '{print $1}'", "$1", "yellow"),
            ("gawk '/pattern/ {print $2}'", "print", "blue"),
            ("echo é🐑 | jq '.foo' | awk '{print}'", "print", "blue"),
            ("echo $(jq '.name')", ".name", "yellow"),
            ("jq '.foo'; echo 'ignore'; jq '.bar'", ".bar", "yellow"),
        ] {
            assert_eq!(color(&spans(&h, cmd), cmd, token), Some(expected), "{cmd}");
        }
    }

    #[test]
    fn sed_version_capture_and_replacement() {
        let h = highlighter(&HighlightingConfig::default());
        let cmd = r"sed 's/.*cpython-([0-9]+\.[0-9]+)\.[0-9]+\+freethreaded.*/\1/p'";
        let output = spans(&h, cmd);
        for (token, expected) in [
            ("s/", "blue"),
            ("0-9", "magenta"),
            (r"\.", "yellow"),
            (r"\+", "yellow"),
            (r"\1", "magenta"),
            ("p'", "blue"),
        ] {
            assert_eq!(color(&output, cmd, token), Some(expected), "{token}");
        }
    }

    #[test]
    fn inline_interpreters() {
        let h = highlighter(&HighlightingConfig::default());
        for (cmd, token, expected) in [
            ("sed -E 's/(foo)+/bar/g' data", "s/", "blue"),
            ("sed -n '/^foo/p'", "^foo", "blue"),
            ("sed -i '' 's#old#new#g' file", "#new", "yellow"),
            ("sed -i.bak 's|x|&|g'", "&", "magenta"),
            ("perl -Mstrict -pe 's/foo/bar/g'", "s/", "cyan"),
            ("perl -E 'say 42'", "say", "cyan"),
            ("python -Ic'print(1)'", "print", "cyan"),
            (
                "python3 -W ignore -c 'for n in range(3): print(n)'",
                "for",
                "blue",
            ),
            ("sh -c 'echo \"$HOME\"' name", "$HOME", "yellow"),
            ("bash -lc 'echo hi'", "echo", "cyan"),
            ("grep -E \"^foo$\" file", "^foo", "blue"),
            ("grep -i -A2 --include '*.rs' 'foo[0-9]+'", "[0", "blue"),
            ("rg -g '*.rs' -t rust 'fn\\s+(\\w+)' src", "\\s", "blue"),
            ("ripgrep -- '-foo.*'", ".*", "blue"),
            ("rg --color always \"^item\\d+$\"", "\\d", "blue"),
        ] {
            assert_eq!(color(&spans(&h, cmd), cmd, token), Some(expected), "{cmd}");
        }
    }

    #[test]
    fn explicit_programs_override_positional_arguments() {
        let h = highlighter(&HighlightingConfig::default());
        for (cmd, first, second, path) in [
            (
                "sed -e '1d' --expression='s/a/b/' 'file'",
                "1d",
                "s/",
                "file",
            ),
            (
                "perl -e 'print 1' -E 'say 2' 'print'",
                "print 1",
                "say 2",
                "print'",
            ),
            (
                "rg -e'^abc' --regexp 'def+$' 'path.*'",
                "^abc",
                "+$",
                "path.*",
            ),
            (
                "grep -f patterns -ie '^red' -e 'blue$' 'text.*'",
                "^red",
                "$",
                "text.*",
            ),
        ] {
            let output = spans(&h, cmd);
            for token in [first, second] {
                let style = color(&output, cmd, token);
                assert!(
                    style.is_some() && style != Some("green"),
                    "{cmd} at {token}"
                );
            }
            assert_eq!(color(&output, cmd, path), Some("green"), "{cmd}");
        }
    }

    #[test]
    fn skip_script_files_and_literal_searches() {
        let mut config = HighlightingConfig::default();
        let h = highlighter(&config);
        config.embedded.enabled = false;
        let shell = highlighter(&config);
        for cmd in [
            "sed -f 'commands.sed' 'input.txt'",
            "perl 'script.pl' -e 'print 1'",
            "python -m module -c 'print(1)'",
            "python3 script.py -c 'print(1)'",
            "sh 'script.sh' -c 'echo hi'",
            "sh -c \"echo $HOME\"",
            "grep -F -e 'a.*' 'b.*'",
            "grep -e pattern 'file.*'",
            "grep -f 'patterns.*' 'input.*'",
            "rg --files -g '*.rs'",
            "rg -e '^foo' --fixed-strings",
            "rg -g 'a.*' -f regexes 'input.*'",
            "rg \"^$pattern\"",
        ] {
            assert_eq!(spans(&h, cmd), spans(&shell, cmd), "{cmd}");
        }
    }

    #[test]
    fn bundled_grammars_are_self_contained() {
        let defaults = toml::from_str(include_str!("../../assets/embedded/defaults.toml")).unwrap();
        let config = HighlightingConfig {
            embedded: defaults,
            ..Default::default()
        };
        config.validate().unwrap();
        let embedded = Embedded::load(&config.embedded).unwrap();
        for rule in config.embedded.rules {
            assert!(
                embedded
                    .syntaxes
                    .find_syntax_by_token(&rule.syntax)
                    .is_some(),
                "{}",
                rule.syntax
            );
        }
        assert!(embedded.syntaxes.find_unlinked_contexts().is_empty());
    }

    #[test]
    fn preserve_shell_styles() {
        let mut config = HighlightingConfig::default();
        let h = highlighter(&config);
        config.embedded.enabled = false;
        let disabled = highlighter(&config);
        for cmd in [
            "echo '.foo'",
            "awk -f 'print.awk'",
            "gawk -ffile '{print}'",
            "jq --from-file=code '.foo'",
            "jq -rf 'filter.jq' '.foo'",
            "jq --arg x '.value'",
            "jq unquoted '.file'",
            "jq \"$filter.foo\"",
            "jq \".foo$(echo hi)\"",
            "jq \".foo\\\"bar\"",
            "jq '.foo'bar",
            "jq '.foo''.bar'",
            "jq $'.foo'",
            "jq ''",
            "jq '.foo'\"suffix\"",
        ] {
            assert_eq!(spans(&h, cmd), spans(&disabled, cmd), "{cmd}");
        }
        let cmd = "jq --arg x '.value' '.foo' '.file'";
        let output = spans(&h, cmd);
        for at in [".value", "'.foo'", ".file"] {
            assert_eq!(color(&output, cmd, at), Some("green"));
        }
        assert_eq!(color(&output, cmd, ".foo"), Some("yellow"));
        assert_eq!(color(&spans(&disabled, cmd), cmd, ".foo"), Some("green"));
    }

    #[test]
    fn custom_grammar_and_selectors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("bad.sublime-syntax"), "invalid: [")?;
        fs::write(
            dir.path().join("demo.sublime-syntax"),
            r#"
name: Demo
scope: source.demo
file_extensions: [demoext]
contexts:
  main:
    - match: hello
      scope: keyword.hello.demo
"#,
        )?;
        let mut config: Config = Figment::new()
            .merge(Serialized::defaults(Config::default()))
            .merge(Toml::string(
                r#"
            [[highlighting.embedded.rules]]
            commands = ["run", "runner"]
            flag = "-c"
            options = { "-o" = 1 }
            syntax = "demoext"
            [[highlighting.embedded.rules]]
            commands = ["jq"]
            position = 2
            syntax = "demo"
            [[highlighting.embedded.rules]]
            commands = ["other"]
            syntax = "missing"
            position = 1
            [[highlighting.embedded.rules]]
            commands = ["long"]
            syntax = "Demo"
            flag = "--code"
            "#,
            ))
            .extract()?;
        let c = &mut config.highlighting;
        c.validate()?;
        c.embedded.syntax_dir = Some(dir.path().to_path_buf());
        c.dynamic.callables = false;
        c.dynamic.paths = DynamicConfigType::None;
        let h = highlighter(c);
        for cmd in [
            "run -o '-c' -xc 'hello'",
            "runner -c'hello'",
            "long --code='hello'",
            "jq file 'hello'",
        ] {
            assert_eq!(color(&spans(&h, cmd), cmd, "hello"), Some("blue"), "{cmd}");
        }
        for cmd in ["jq 'hello'", "other 'hello'", "run -- -c 'hello'"] {
            assert_eq!(color(&spans(&h, cmd), cmd, "hello"), Some("green"), "{cmd}");
        }
        c.embedded.rules[0].position = Some(1);
        assert!(c.validate().is_err());
        Ok(())
    }

    #[test]
    fn custom_theme_and_path_precedence() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let theme = dir.path().join("custom.toml");
        fs::write(
            &theme,
            "\"punctuation.accessor.dot.jq\" = \"red\"\n[metadata]\nextends = \"patina\"",
        )?;
        fs::write(dir.path().join(".foo"), "")?;
        let h = highlighter(&HighlightingConfig {
            theme: ThemeSource::File(theme.to_string_lossy().into_owned()),
            ..Default::default()
        });
        let cmd = "jq '.foo' .foo";
        let output = h.highlight(
            cmd,
            &HighlightingRequest::default().with_pwd(dir.path().to_str().unwrap()),
        )?;
        assert_eq!(color(&output, cmd, ".foo"), Some("red"));
        let underlined =
            |pos| {
                output.iter().any(|s| (s.start..s.end).contains(&pos) &&
            matches!(&s.style, SpanStyle::Static(style) if style.underline == Some(true)))
            };
        assert!(!underlined(4));
        assert!(underlined(10));
        Ok(())
    }

    #[test]
    fn respect_line_limit_and_predicate() -> Result<()> {
        let cmd = "jq '.name'";
        let h = highlighter(&HighlightingConfig {
            max_line_length: 5,
            ..Default::default()
        });
        assert!(spans(&h, cmd).is_empty());
        let h = highlighter(&HighlightingConfig::default());
        let request = HighlightingRequest::default().with_predicate(|r| r.end <= 2);
        assert!(h.highlight(cmd, &request)?.iter().all(|s| s.end <= 2));
        Ok(())
    }
}
