// SPDX-License-Identifier: Apache-2.0

//! Language representation from configuration file.

use std::collections::HashMap;
use std::path::PathBuf;

use indexmap::IndexMap;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::language::option::ConfigValue;

/// Language definition from configuration file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanguageDef {
    #[serde(flatten)]
    exec_type: ExecType,

    /// The name the submission source takes inside the run directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    src_rename: Option<String>,

    /// The extension of the default source file name `main.<extension>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    src_extension: Option<String>,

    /// The name the compiled artifact takes inside the run directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    out_rename: Option<String>,

    /// The extension appended to the default artifact name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    out_extension: Option<String>,

    /// Environment variables inherited by every stage of the language.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    env: HashMap<String, String>,

    /// Regular expressions that reject a submission when a line matches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reject: Vec<RejectRule>,

    #[serde(default)]
    options: IndexMap<String, ConfigDef>,
    version: Option<String>,
}

/// A command of one language stage and the environment it runs in.
///
/// `command` is a shell template whose first word of every command (including
/// the commands joined with `&&`) must be an absolute path. `allow_exec` lists
/// the executables the command implicitly runs — compiler helpers such as
/// `cc1`, `as` or `ld` — as absolute paths, where `*` matches one path
/// component. The main executable is derived from `command` and does not need
/// to be repeated here. `env` adds or overrides environment variables for the
/// process and its children; the value may use the same path placeholders as
/// `command`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CommandDef {
    /// The command template.
    pub command: String,

    /// Extra executables the command may start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_exec: Vec<PathBuf>,

    /// Environment variables set for this command.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
}

impl CommandDef {
    /// The command template.
    #[must_use]
    pub fn command(&self) -> &str {
        &self.command
    }

    /// The extra executables the command may start.
    #[must_use]
    pub fn allow_exec(&self) -> &[PathBuf] {
        &self.allow_exec
    }

    /// The environment variables set for this command.
    #[must_use]
    pub fn env(&self) -> &HashMap<String, String> {
        &self.env
    }

    /// The absolute path of the first word of every command in the template.
    ///
    /// A template may join several commands with `&&`; each command's first
    /// word must be an absolute path so the sandbox never depends on `PATH`.
    /// Returns the first offending word on error.
    ///
    /// # Errors
    ///
    /// Returns a message when a command starts with a relative program name.
    pub fn program_paths(&self) -> Result<Vec<PathBuf>, String> {
        let mut programs = Vec::new();
        for command in self.command.split("&&") {
            let mut words = command.split_whitespace();
            let Some(first) = words.next() else {
                continue;
            };
            if first.starts_with('{') {
                // A placeholder that expands to a command; checked after
                // rendering by the pipeline.
                continue;
            }
            if !first.starts_with('/') {
                return Err(format!(
                    "the command `{}` must start with an absolute path, found `{first}`",
                    command.trim()
                ));
            }
            programs.push(PathBuf::from(first));
        }
        Ok(programs)
    }
}

/// Execution type of the language.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "exec_type")]
pub enum ExecType {
    /// The language is compiled to a binary, which can be executed directly.
    Binary {
        /// Compilation command for the language.
        compile: CommandDef,
    },
    /// The language is compiled to an intermediate representation, which is
    /// then executed with another command.
    ByteCode {
        /// Compilation command for the language.
        compile: CommandDef,
        /// Execution command for the intermediate representation.
        execute: CommandDef,
    },
    /// The language is executed directly with a command.
    SourceCode {
        /// An optional command to check the syntax of the code.
        check: Option<CommandDef>,
        /// Execution command for the source code.
        execute: CommandDef,
    },
}

/// A pattern that rejects a submission when any line matches it.
#[derive(Debug, Clone)]
pub struct RejectRule {
    /// The pattern as written in the configuration.
    pattern: String,

    /// The compiled regular expression, matched line by line.
    regex: Regex,
}

impl RejectRule {
    /// Whether `source` contains a line matching the rule.
    #[must_use]
    pub fn is_match(&self, source: &str) -> bool {
        self.regex.is_match(source)
    }

    /// The pattern as written in the configuration.
    #[must_use]
    pub fn pattern(&self) -> &str {
        &self.pattern
    }
}

impl Serialize for RejectRule {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.pattern)
    }
}

impl<'de> Deserialize<'de> for RejectRule {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let pattern = String::deserialize(deserializer)?;
        let regex = RegexBuilder::new(&pattern)
            .multi_line(true)
            .build()
            .map_err(de::Error::custom)?;

        Ok(Self { pattern, regex })
    }
}

/// Additional dynamic configuration definition for the language.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum ConfigDef {
    /// A boolean configuration.
    Bool {
        /// Where to put the `enable` value. Often a variable in compilation or
        /// execution command.
        target: String,
        /// Default value of the configuration.
        default: bool,
        /// Value to enable the configuration.
        enable: String,
    },
    /// An enumeration configuration.
    Enum {
        /// Where to put the value of the `variants` configuration
        target: String,
        /// Default variant of the configuration.
        default: String,
        /// Variants of the configuration with their corresponding values.
        variants: IndexMap<String, String>,
    },
}

impl LanguageDef {
    /// The execution type of the language.
    #[must_use]
    pub fn exec_type(&self) -> &ExecType {
        &self.exec_type
    }

    /// The name the submission source takes inside the run directory.
    #[must_use]
    pub fn src_rename(&self) -> Option<&str> {
        self.src_rename.as_deref()
    }

    /// The extension of the default source file name.
    #[must_use]
    pub fn src_extension(&self) -> Option<&str> {
        self.src_extension.as_deref()
    }

    /// The name the compiled artifact takes inside the run directory.
    #[must_use]
    pub fn out_rename(&self) -> Option<&str> {
        self.out_rename.as_deref()
    }

    /// The extension appended to the default artifact name.
    #[must_use]
    pub fn out_extension(&self) -> Option<&str> {
        self.out_extension.as_deref()
    }

    /// Environment variables inherited by every stage of the language.
    #[must_use]
    pub fn env(&self) -> &HashMap<String, String> {
        &self.env
    }

    /// Regular expressions that reject a submission when a line matches.
    #[must_use]
    pub fn reject(&self) -> &[RejectRule] {
        &self.reject
    }

    /// The options the language exposes to its users.
    #[must_use]
    pub fn options(&self) -> &IndexMap<String, ConfigDef> {
        &self.options
    }

    /// The shell expression that reports the toolchain version, if the
    /// language definition carries one.
    #[must_use]
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }
}

impl ExecType {
    /// The command that compiles the source.
    ///
    /// Returns `None` for [`SourceCode`](Self::SourceCode), which is executed
    /// directly.
    #[must_use]
    pub fn compile(&self) -> Option<&CommandDef> {
        match self {
            Self::Binary { compile } | Self::ByteCode { compile, .. } => Some(compile),
            Self::SourceCode { .. } => None,
        }
    }

    /// The command that checks the source for syntax errors.
    ///
    /// Only [`SourceCode`](Self::SourceCode) languages define one.
    #[must_use]
    pub fn check(&self) -> Option<&CommandDef> {
        match self {
            Self::SourceCode { check, .. } => check.as_ref(),
            _ => None,
        }
    }

    /// The command that executes the program.
    ///
    /// Returns `None` for [`Binary`](Self::Binary), which is executed
    /// directly.
    #[must_use]
    pub fn execute(&self) -> Option<&CommandDef> {
        match self {
            Self::ByteCode { execute, .. } | Self::SourceCode { execute, .. } => Some(execute),
            Self::Binary { .. } => None,
        }
    }
}

impl ConfigDef {
    /// The placeholder this option feeds, without the surrounding braces.
    #[must_use]
    pub fn target(&self) -> &str {
        match self {
            Self::Bool { target, .. } | Self::Enum { target, .. } => target,
        }
    }

    /// The fragment this option contributes to its target.
    ///
    /// `value` overrides the default variant or flag. A boolean option that is
    /// disabled contributes nothing, an enabled one contributes its `enable`
    /// text, and an enumeration contributes the value of the selected variant.
    ///
    /// # Errors
    ///
    /// Returns a message when `value` does not fit the option, for example a
    /// boolean override for an enumeration option or an unknown variant.
    pub fn resolve(&self, value: Option<&ConfigValue>) -> Result<Option<String>, String> {
        match self {
            Self::Bool {
                default, enable, ..
            } => match value {
                None => Ok(default.then(|| enable.clone())),
                Some(ConfigValue::Bool(enabled)) => Ok(enabled.then(|| enable.clone())),
                Some(ConfigValue::Enum(_)) => {
                    Err("expected a boolean value, found an enumeration value".to_owned())
                }
            },
            Self::Enum {
                default, variants, ..
            } => match value {
                None => Ok(variants.get(default).cloned()),
                Some(ConfigValue::Enum(variant)) => variants
                    .get(variant)
                    .cloned()
                    .map(Some)
                    .ok_or_else(|| format!("unknown variant `{variant}`")),
                Some(ConfigValue::Bool(_)) => {
                    Err("expected an enumeration value, found a boolean value".to_owned())
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use indexmap::{IndexMap, indexmap};
    use serde_json::{from_str as json_from_str, to_string_pretty};
    use toml::{from_str, to_string, toml};

    use super::{CommandDef, ConfigDef, ExecType, LanguageDef};

    #[test]
    fn test_language() {
        let c_def = LanguageDef {
            exec_type: ExecType::Binary {
                compile: CommandDef {
                    command: "/usr/bin/gcc {...flags} -o {out_file} {src_file}".into(),
                    allow_exec: Vec::new(),
                    env: HashMap::new(),
                },
            },

            src_rename: None,
            src_extension: None,
            out_rename: None,
            out_extension: None,
            env: HashMap::new(),
            reject: Vec::new(),

            options: indexmap! {
                "O2".into() => ConfigDef::Bool {
                    default: true,
                    target: "flags".into(),
                    enable: "-O2".into()
                },
                "version".into() => ConfigDef::Enum {
                    default: "C99".into(),
                    variants: indexmap! {
                        "C99".into() => "-std=c99".into(),
                        "C11".into() => "-std=c11".into()
                    },
                    target: "flags".into()
                }
            },
            version: Some("$(gcc --version)".into()),
        };

        let languages = HashMap::from([("C".to_string(), c_def)]);

        let json = to_string_pretty(&languages).unwrap();

        println!("{json}");

        println!(
            "{:#?}",
            json_from_str::<HashMap<String, LanguageDef>>(&json).unwrap()
        );

        let toml = to_string(&languages).unwrap();
        println!("{toml}");
    }

    #[test]
    fn test_deserialize() {
        let toml = toml! {
            [C]
            message = "使用 $(gcc --version)。"
            exec_type = "binary"
            [C.compile]
            command = "/usr/bin/gcc {...flags} -lm -Wall -o {out_file} {src_file}"

            [C.options.O2]
            type = "bool"
            target = "flags"
            default = true
            enable = "-O2"

            [C.options.version]
            type = "enum"
            target = "flags"
            default = "C99"

            [C.options.version.variants]
            C99 = "-std=c99"
            C11 = "-std=c11"

            ["C++"]
            exec_type = "binary"
            ["C++".compile]
            command = "/usr/bin/g++ {...flags} -o {out_file} {src_file}"

            ["C++".options.O2]
            type = "bool"
            target = "flags"
            default = true
            enable = "-O2"

            ["C++".options.version]
            type = "enum"
            target = "flags"
            default = "C++17"

            ["C++".options.version.variants]
            "C++98" = "-std=c++98"
            "C++11" = "-std=c++11"
            "C++14" = "-std=c++14"
            "C++17" = "-std=c++17"
            "C++20" = "-std=c++20"
        };

        let languages: HashMap<String, LanguageDef> = from_str(&toml.to_string()).unwrap();

        println!("{languages:#?}");
    }

    #[test]
    fn deserialize_config_demo() {
        let input = include_str!("../../../../config-demo/executors.toml");
        let output = from_str::<IndexMap<String, LanguageDef>>(input).unwrap();

        println!("{output:#?}");

        let csharp = output.get("C#").expect("C# is missing from the demo");
        assert!(
            csharp
                .reject()
                .iter()
                .any(|rule| rule.is_match("\u{feff}  #:property PublishAot=true\n")),
            "the C# reject rule did not match a directive line"
        );
        assert!(
            !csharp
                .reject()
                .iter()
                .any(|rule| rule.is_match("Console.WriteLine(\"#:not a directive\");\n")),
            "the C# reject rule matched ordinary source"
        );
    }

    #[test]
    fn deserializes_env_and_reject_rules() {
        let languages: HashMap<String, LanguageDef> = from_str(
            r#"
[C]
exec_type = "source_code"
env = { STAGE = "all" }
reject = ['^\s*#[^\s]*:']

[C.execute]
command = "/bin/cat {src_file}"
env = { STAGE = "run" }
"#,
        )
        .expect("invalid language definition");

        let language = languages.get("C").expect("missing language");
        assert_eq!(language.env().get("STAGE").map(String::as_str), Some("all"));
        assert_eq!(language.reject().len(), 1);
        assert!(language.reject()[0].is_match("#:property X=1\n"));
        assert!(!language.reject()[0].is_match("Console.WriteLine(1);\n"));
        assert_eq!(
            language
                .exec_type()
                .execute()
                .expect("missing execute")
                .env()
                .get("STAGE")
                .map(String::as_str),
            Some("run")
        );
    }

    #[test]
    fn rejects_an_invalid_reject_pattern_at_load() {
        let error = from_str::<HashMap<String, LanguageDef>>(
            r#"
[C]
exec_type = "source_code"
reject = ["("]

[C.execute]
command = "/bin/cat {src_file}"
"#,
        )
        .expect_err("an invalid pattern was accepted");

        assert!(error.to_string().contains("regex"), "{error}");
    }
}
