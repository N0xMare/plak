use super::{ArgAction, Command, Subcommand};

#[derive(Debug, Subcommand)]
pub(super) enum McpAction {
    Add {
        id: Option<String>,
        #[arg(long, value_parser = ["user", "global", "project"])]
        scope: Option<String>,
        #[arg(long)]
        url: Option<String>,
        #[arg(long = "bearer-secret", value_name = "SECRET_NAME")]
        bearer_secret: Option<String>,
        #[arg(long = "header", value_name = "NAME=VALUE")]
        header: Vec<String>,
        #[arg(long = "header-secret", value_name = "NAME=SECRET_NAME")]
        header_secret: Vec<String>,
        #[arg(long = "env", value_name = "KEY=VALUE")]
        env: Vec<String>,
        #[arg(long = "secret-env", value_name = "KEY=SECRET_NAME")]
        secret_env: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        tools: Option<Vec<String>>,
        #[arg(long = "startup-seconds")]
        startup_seconds: Option<u16>,
        #[arg(long = "call-seconds")]
        call_seconds: Option<u16>,
        #[arg(long, action = ArgAction::SetTrue)]
        replace: bool,
        #[arg(last = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    List,
    Show {
        id: Option<String>,
    },
    Test {
        id: Option<String>,
    },
    Remove {
        id: Option<String>,
        #[arg(long, value_parser = ["user", "global", "project"])]
        scope: Option<String>,
        #[arg(long, action = ArgAction::SetTrue)]
        force: bool,
    },
    Enable {
        id: Option<String>,
        #[arg(long)]
        template: Option<String>,
        #[arg(long = "tool")]
        tool: Vec<String>,
    },
    Disable {
        id: Option<String>,
        #[arg(long)]
        template: Option<String>,
    },
}

fn write_scope(
    scope: Option<&str>,
) -> Result<Option<crate::product_config::ConfigWriteScope>, String> {
    scope
        .map(|scope| {
            crate::product_config::ConfigWriteScope::parse(scope)
                .ok_or_else(|| "--scope must be user|global|project".to_owned())
        })
        .transpose()
}

/// `KEY=VALUE` pairs of one repeated flag; a key given twice is refused.
fn pairs(
    flag: &str,
    values: Vec<String>,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let mut out = std::collections::BTreeMap::new();
    for value in values {
        let Some((key, value)) = value.split_once('=') else {
            return Err(format!(
                "{flag} takes NAME=VALUE; one value has no `=` (it is not repeated here)"
            ));
        };
        if out.insert(key.to_owned(), value.to_owned()).is_some() {
            return Err(format!("{flag} names {key} twice"));
        }
    }
    Ok(out)
}

/// Every secret an `mcp add` names must be a secret *name*; a rejected one
/// may be a pasted value, so it is never repeated back.
fn secret_references_are_names(
    transport: &crate::product_config::McpTransport,
) -> Result<(), String> {
    let named: Vec<(&str, &String)> = match transport {
        crate::product_config::McpTransport::Stdio { secret_env, .. } => secret_env
            .values()
            .map(|name| ("--secret-env", name))
            .collect(),
        crate::product_config::McpTransport::Http {
            bearer_secret,
            secret_headers,
            ..
        } => bearer_secret
            .iter()
            .map(|name| ("--bearer-secret", name))
            .chain(
                secret_headers
                    .values()
                    .map(|name| ("--header-secret", name)),
            )
            .collect(),
    };
    for (flag, name) in named {
        if crate::product_secrets::validate_secret_name(name).is_err() {
            return Err(format!(
                "{flag} takes the name of a stored secret ([a-z][a-z0-9-]{{0,31}}), never its value; the value given is not shown. Store the value with `plakd secret set <name>`"
            ));
        }
    }
    Ok(())
}

impl McpAction {
    pub(super) fn into_command(self) -> Result<Command, String> {
        use crate::commands::mcp::McpCommand;
        let help = || {
            Ok(Command::CommandHelp {
                command: "mcp".to_owned(),
            })
        };
        let command = match self {
            Self::Add { id: None, .. }
            | Self::Show { id: None }
            | Self::Test { id: None }
            | Self::Remove { id: None, .. }
            | Self::Enable { id: None, .. }
            | Self::Disable { id: None, .. } => return help(),
            Self::Add {
                id: Some(id),
                scope,
                url,
                bearer_secret,
                header,
                header_secret,
                env,
                secret_env,
                tools,
                startup_seconds,
                call_seconds,
                replace,
                command,
            } => {
                let transport = match (url, command.split_first()) {
                    (Some(_), Some(_)) => {
                        return Err(
                            "mcp add takes either --url or a command after `--`, not both"
                                .to_owned(),
                        );
                    }
                    (None, None) => {
                        return Err("mcp add needs a command after `--` (stdio) or --url (http): plakd mcp add <id> -- <command> [args...]".to_owned());
                    }
                    (Some(url), None) => {
                        for (flag, given) in [
                            ("--env", !env.is_empty()),
                            ("--secret-env", !secret_env.is_empty()),
                        ] {
                            if given {
                                return Err(format!("{flag} applies only to a stdio server"));
                            }
                        }
                        crate::product_config::McpTransport::Http {
                            url,
                            bearer_secret,
                            headers: pairs("--header", header)?,
                            secret_headers: pairs("--header-secret", header_secret)?,
                        }
                    }
                    (None, Some((program, args))) => {
                        for (flag, given) in [
                            ("--bearer-secret", bearer_secret.is_some()),
                            ("--header", !header.is_empty()),
                            ("--header-secret", !header_secret.is_empty()),
                        ] {
                            if given {
                                return Err(format!("{flag} applies only to an http server"));
                            }
                        }
                        crate::product_config::McpTransport::Stdio {
                            command: program.clone(),
                            args: args.to_vec(),
                            env: pairs("--env", env)?,
                            secret_env: pairs("--secret-env", secret_env)?,
                        }
                    }
                };
                secret_references_are_names(&transport)?;
                McpCommand::Add {
                    id,
                    scope: write_scope(scope.as_deref())?.unwrap_or_default(),
                    server: crate::product_config::McpServerConfig {
                        transport,
                        tools,
                        startup_seconds: startup_seconds
                            .unwrap_or(crate::product_config::DEFAULT_MCP_STARTUP_SECONDS),
                        call_seconds: call_seconds
                            .unwrap_or(crate::product_config::DEFAULT_MCP_CALL_SECONDS),
                        placement: None,
                    },
                    replace,
                }
            }
            Self::List => McpCommand::List,
            Self::Show { id: Some(id) } => McpCommand::Show { id },
            Self::Test { id: Some(id) } => McpCommand::Test { id },
            Self::Remove {
                id: Some(id),
                scope,
                force,
            } => McpCommand::Remove {
                id,
                scope: write_scope(scope.as_deref())?,
                force,
            },
            Self::Enable {
                id: Some(id),
                template,
                tool,
            } => McpCommand::Enable {
                id,
                template: template.ok_or("mcp enable needs --template <name>")?,
                tools: tool,
            },
            Self::Disable {
                id: Some(id),
                template,
            } => McpCommand::Disable {
                id,
                template: template.ok_or("mcp disable needs --template <name>")?,
            },
        };
        Ok(Command::Mcp(command))
    }
}
