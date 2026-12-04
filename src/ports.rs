use std::collections::HashMap;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::project::Host;
use crate::worktree;

const REFRESH_LOCAL: Duration = Duration::from_secs(15);
const REFRESH_SSH: Duration = Duration::from_secs(30);
const PS_MARKER: &str = "---QUAY-PORTS-PS---";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListeningPort {
    pub address: String,
    pub port: u16,
    pub pid: Option<u32>,
    pub owner: Option<String>,
    pub process: Option<String>,
    pub command: Option<String>,
    pub system: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProcessInfo {
    user: String,
    comm: String,
    args: String,
}

#[derive(Clone)]
struct Snapshot {
    ports: Vec<ListeningPort>,
    fetched_at: u64,
}

pub struct HostAnswered(pub String);

impl EventEmitter<HostAnswered> for PortsSummary {}

pub struct PortsSummary {
    host: Option<Host>,
    snapshot: Option<Result<Snapshot, String>>,
    show_system: bool,
    loading: bool,
    generation: u64,
    _poll: Task<()>,
    _manual: Task<()>,
}

impl PortsSummary {
    pub fn new() -> Self {
        Self {
            host: None,
            snapshot: None,
            show_system: false,
            loading: false,
            generation: 0,
            _poll: Task::ready(()),
            _manual: Task::ready(()),
        }
    }

    /// Switches the active host; `None` or switching away stops polling idle hosts.
    pub fn set_host(&mut self, host: Option<Host>, cx: &mut Context<Self>) {
        if self.host == host {
            return;
        }
        self.host = host.clone();
        self.generation += 1;
        self.snapshot = None;
        self._manual = Task::ready(());
        match host {
            Some(host) => {
                self.loading = true;
                self._poll = Self::watch(host, self.generation, cx);
            }
            None => {
                self.loading = false;
                self._poll = Task::ready(());
            }
        }
        cx.notify();
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let generation = self.generation;
        self.loading = true;
        cx.notify();
        self._manual = cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { fetch(&host) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.apply(result, cx);
                this.loading = false;
                cx.notify();
            });
        });
    }

    fn watch(host: Host, generation: u64, cx: &mut Context<Self>) -> Task<()> {
        let interval = match host {
            Host::Local => REFRESH_LOCAL,
            Host::Ssh(_) => REFRESH_SSH,
        };
        cx.spawn(async move |this, cx| {
            loop {
                let target = host.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move { fetch(&target) })
                    .await;
                let keep_going = this
                    .update(cx, |this, cx| {
                        if this.generation != generation {
                            return false;
                        }
                        this.apply(result, cx);
                        this.loading = false;
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
                cx.background_executor().timer(interval).await;
            }
        })
    }

    fn apply(&mut self, result: Result<Vec<ListeningPort>, String>, cx: &mut Context<Self>) {
        if let (Ok(_), Some(Host::Ssh(dest))) = (&result, &self.host) {
            cx.emit(HostAnswered(dest.clone()));
        }
        self.snapshot = Some(result.map(|ports| Snapshot {
            ports,
            fetched_at: now(),
        }));
    }
}

impl Render for PortsSummary {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(host) = self.host.clone() else {
            return div().into_any_element();
        };
        let subtle = cx.theme().muted_foreground;
        let count_text = match &self.snapshot {
            None => "…".to_string(),
            Some(Err(_)) => "—".to_string(),
            Some(Ok(snap)) => visible_ports(&snap.ports, self.show_system)
                .count()
                .to_string(),
        };
        let chip = h_flex()
            .gap_1()
            .text_xs()
            .text_color(subtle)
            .child(Icon::new(IconName::EthernetPort).size_3())
            .child(
                div()
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(count_text),
            );

        let entity = cx.entity();
        let refresh_entity = entity.clone();
        let snapshot = self.snapshot.clone();
        let show_system = self.show_system;
        let loading = self.loading;
        let host_label = host.label();

        Popover::new("ports-card")
            .anchor(Anchor::BottomLeft)
            .appearance(false)
            .trigger(
                Button::new("ports-chip")
                    .ghost()
                    .h(px(20.))
                    .px_1p5()
                    .rounded_sm()
                    .accessibility_label("Listening ports")
                    .child(chip),
            )
            .on_open_change(move |open, _, cx| {
                if *open {
                    refresh_entity.update(cx, |this, cx| this.refresh(cx));
                }
            })
            .content(move |_, _, cx| {
                card(
                    &host_label,
                    snapshot.as_ref(),
                    show_system,
                    loading,
                    &entity,
                    cx,
                )
            })
            .into_any_element()
    }
}

fn card(
    host_label: &str,
    snapshot: Option<&Result<Snapshot, String>>,
    show_system: bool,
    loading: bool,
    entity: &Entity<PortsSummary>,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    let subtle = theme.muted_foreground;
    let mono = theme.mono_font_family.clone();

    let system_count = snapshot
        .and_then(|r| r.as_ref().ok())
        .map_or(0, |s| s.ports.iter().filter(|p| p.system).count());

    let toggle_entity = entity.clone();
    let refresh_entity = entity.clone();

    let body = match snapshot {
        None => div()
            .text_xs()
            .text_color(subtle)
            .child("Reading listening ports…")
            .into_any_element(),
        Some(Err(err)) => div()
            .text_xs()
            .text_color(theme.danger)
            .child(err.clone())
            .into_any_element(),
        Some(Ok(snap)) => {
            let rows: Vec<_> = visible_ports(&snap.ports, show_system)
                .map(|p| port_row(p, &mono, cx))
                .collect();
            if rows.is_empty() {
                let empty = if system_count > 0 {
                    "No user-owned ports listening"
                } else {
                    "No listening ports"
                };
                div()
                    .text_xs()
                    .text_color(subtle)
                    .child(empty)
                    .into_any_element()
            } else {
                v_flex()
                    .id("ports-list")
                    .max_h(px(300.))
                    .overflow_y_scroll()
                    .gap_2()
                    .children(rows)
                    .into_any_element()
            }
        }
    };

    let footer = if loading && snapshot.is_some() {
        Some("Refreshing…".to_string())
    } else if let Some(Ok(snap)) = snapshot {
        Some(format!(
            "Updated {}",
            ago(now().saturating_sub(snap.fetched_at))
        ))
    } else {
        None
    };

    v_flex()
        .w(px(440.))
        .p_3()
        .gap_2p5()
        .rounded(px(6.))
        .bg(theme.popover)
        .border_1()
        .border_color(theme.input)
        .shadow_lg()
        .child(
            h_flex()
                .gap_2()
                .justify_between()
                .child(
                    h_flex()
                        .min_w_0()
                        .gap_1p5()
                        .child(
                            div()
                                .text_size(rems(0.8125))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child("Listening ports"),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(subtle)
                                .child(host_label.to_string()),
                        ),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .gap_1()
                        .when(system_count > 0, |row| {
                            row.child(
                                Button::new("ports-system-toggle")
                                    .ghost()
                                    .xsmall()
                                    .icon(if show_system {
                                        IconName::EyeOff
                                    } else {
                                        IconName::Eye
                                    })
                                    .label(if show_system {
                                        format!("Hide system ({system_count})")
                                    } else {
                                        format!("System ({system_count})")
                                    })
                                    .on_click(move |_, _, cx| {
                                        toggle_entity.update(cx, |this, cx| {
                                            this.show_system = !this.show_system;
                                            cx.notify();
                                        });
                                    }),
                            )
                        })
                        .child(
                            Button::new("ports-refresh")
                                .ghost()
                                .xsmall()
                                .icon(IconName::RefreshCw)
                                .tooltip("Refresh")
                                .on_click(move |_, _, cx| {
                                    refresh_entity.update(cx, |this, cx| this.refresh(cx));
                                }),
                        ),
                ),
        )
        .child(div().h_px().bg(theme.border))
        .child(body)
        .children(footer.map(|text| div().text_xs().text_color(subtle).child(text)))
}

fn port_row(port: &ListeningPort, mono: &SharedString, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    let subtle = theme.muted_foreground;
    let bind = format!("{}:{}", port.address, port.port);
    let id = ElementId::from(SharedString::from(format!(
        "port:{}:{}",
        bind,
        port.pid.unwrap_or(0)
    )));
    let process = port.process.as_deref().unwrap_or("system").to_string();
    let meta = match (port.pid, port.owner.as_deref()) {
        (Some(pid), Some(owner)) => format!("pid {pid} · {owner}"),
        (Some(pid), None) => format!("pid {pid}"),
        (None, Some(owner)) => owner.to_string(),
        (None, None) => "system".to_string(),
    };

    v_flex()
        .id(id)
        .gap_0p5()
        .child(
            h_flex()
                .gap_2()
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(mono.clone())
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(bind),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if port.system {
                            subtle
                        } else {
                            theme.foreground
                        })
                        .child(process),
                )
                .child(div().flex_1())
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(mono.clone())
                        .text_xs()
                        .text_color(subtle)
                        .child(meta),
                ),
        )
        .children(port.command.as_ref().map(|cmd| {
            div()
                .min_w_0()
                .truncate()
                .font_family(mono.clone())
                .text_xs()
                .text_color(subtle)
                .child(cmd.clone())
        }))
}

fn visible_ports(
    ports: &[ListeningPort],
    show_system: bool,
) -> impl Iterator<Item = &ListeningPort> {
    ports.iter().filter(move |p| show_system || !p.system)
}

fn fetch(host: &Host) -> Result<Vec<ListeningPort>, String> {
    match host {
        Host::Local => {
            let ss_out = Command::new("ss")
                .arg("-tlnpH")
                .output()
                .map_err(|e| format!("Failed to run ss: {e}"))?;
            if !ss_out.status.success() {
                let err = String::from_utf8_lossy(&ss_out.stderr).trim().to_string();
                return Err(if err.is_empty() {
                    "ss failed".into()
                } else {
                    err
                });
            }
            // -ww prevents ps from truncating args to 80 columns when stdout is piped.
            let ps = |wide: &[&str]| {
                Command::new("ps")
                    .args(wide)
                    .args(["-eo", "pid=,user=,comm=,args="])
                    .output()
            };
            let ps_out = ps(&["-ww"])
                .and_then(|out| {
                    if out.status.success() {
                        Ok(out)
                    } else {
                        ps(&[])
                    }
                })
                .map_err(|e| format!("Failed to run ps: {e}"))?;
            let ss_text = String::from_utf8_lossy(&ss_out.stdout);
            let ps_text = if ps_out.status.success() {
                String::from_utf8_lossy(&ps_out.stdout)
            } else {
                Default::default()
            };
            Ok(parse_ports(&ss_text, &ps_text))
        }
        Host::Ssh(dest) => {
            let remote = format!(
                "ss -tlnpH && printf '\\n{PS_MARKER}\\n' && (ps -ww -eo pid=,user=,comm=,args= 2>/dev/null || ps -eo pid=,user=,comm=,args=)"
            );
            let out = worktree::ssh(dest, &remote)
                .output()
                .map_err(|e| format!("Failed to run ssh: {e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return Err(if err.is_empty() {
                    format!("ssh to {dest} failed")
                } else {
                    err
                });
            }
            let combined = String::from_utf8_lossy(&out.stdout);
            let (ss_text, ps_text) = combined
                .split_once(&format!("\n{PS_MARKER}\n"))
                .or_else(|| combined.split_once(&format!("{PS_MARKER}\n")))
                .unwrap_or((combined.as_ref(), ""));
            Ok(parse_ports(ss_text, ps_text))
        }
    }
}

pub(crate) fn parse_ports(ss_output: &str, ps_output: &str) -> Vec<ListeningPort> {
    let procs = parse_ps(ps_output);
    let mut ports = Vec::new();
    for line in ss_output.lines() {
        parse_ss_line(line, &procs, &mut ports);
    }
    ports.sort_by(|a, b| {
        a.port
            .cmp(&b.port)
            .then_with(|| a.address.cmp(&b.address))
            .then_with(|| a.pid.cmp(&b.pid))
    });
    ports.dedup_by(|a, b| a.port == b.port && a.address == b.address && a.pid == b.pid);
    ports
}

fn parse_ps(ps_output: &str) -> HashMap<u32, ProcessInfo> {
    let mut map = HashMap::new();
    for line in ps_output.lines() {
        let Some((pid_str, rest)) = next_token(line) else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        let Some((user, rest)) = next_token(rest) else {
            continue;
        };
        let rest = rest.trim_start();
        if rest.is_empty() {
            continue;
        }
        let (comm, args) = split_comm_args(rest);
        map.insert(
            pid,
            ProcessInfo {
                user: user.to_string(),
                comm: comm.to_string(),
                args: args.to_string(),
            },
        );
    }
    map
}

/// Splits `comm` and `args` from `ps -o pid=,user=,comm=,args=`, keeping spaced `comm`
/// names like `GUI Thread` intact when `ps` pads `comm` to its 15-char column.
fn split_comm_args(rest: &str) -> (&str, &str) {
    if let Some(gap) = rest.find("  ")
        && rest[..gap].chars().count() <= 15
    {
        return (rest[..gap].trim_end(), rest[gap..].trim_start());
    }
    match next_token(rest) {
        Some((comm, args)) => (comm, args.trim_start()),
        None => (rest.trim_end(), ""),
    }
}

fn parse_ss_line(line: &str, procs: &HashMap<u32, ProcessInfo>, out: &mut Vec<ListeningPort>) {
    let Some((state, rest)) = next_token(line) else {
        return;
    };
    if state != "LISTEN" {
        return;
    }
    let Some((_, rest)) = next_token(rest) else {
        return;
    };
    let Some((_, rest)) = next_token(rest) else {
        return;
    };
    let Some((local, rest)) = next_token(rest) else {
        return;
    };
    let Some((_, rest)) = next_token(rest) else {
        return;
    };
    let Some((address, port_str)) = local.rsplit_once(':') else {
        return;
    };
    let Ok(port) = port_str.parse::<u16>() else {
        return;
    };

    let entries = parse_ss_users(rest.trim());
    if entries.is_empty() {
        out.push(ListeningPort {
            address: address.to_string(),
            port,
            pid: None,
            owner: None,
            process: None,
            command: None,
            system: true,
        });
        return;
    }

    let mut seen_pids = Vec::new();
    let mut emitted = false;
    for (ss_name, pid) in entries {
        if let Some(pid) = pid {
            if seen_pids.contains(&pid) {
                continue;
            }
            seen_pids.push(pid);
            let info = procs.get(&pid);
            let process = resolve_process_name(Some(ss_name), info);
            out.push(ListeningPort {
                address: address.to_string(),
                port,
                pid: Some(pid),
                owner: info.map(|p| p.user.clone()),
                process,
                command: info.and_then(|p| (!p.args.is_empty()).then(|| p.args.clone())),
                system: false,
            });
            emitted = true;
        } else if !emitted {
            out.push(ListeningPort {
                address: address.to_string(),
                port,
                pid: None,
                owner: None,
                process: (!ss_name.is_empty()).then(|| ss_name.to_string()),
                command: None,
                system: true,
            });
            emitted = true;
        }
    }
}

fn parse_ss_users(users_col: &str) -> Vec<(&str, Option<u32>)> {
    let mut result = Vec::new();
    let mut rest = users_col;
    while let Some(start) = rest.find("(\"") {
        let after_quote = &rest[start + 2..];
        let Some(name_end) = after_quote.find('"') else {
            break;
        };
        let name = &after_quote[..name_end];
        let tail = &after_quote[name_end + 1..];
        let close = tail.find(')').unwrap_or(tail.len());
        let tuple_tail = &tail[..close];
        let pid = tuple_tail.find("pid=").and_then(|ix| {
            let digits = &tuple_tail[ix + 4..];
            let end = digits
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(digits.len());
            digits[..end].parse::<u32>().ok()
        });
        result.push((name, pid));
        rest = &tail[close..];
    }
    result
}

fn resolve_process_name(ss_name: Option<&str>, ps_info: Option<&ProcessInfo>) -> Option<String> {
    let ps = match ps_info {
        Some(info) => info,
        None => return ss_name.filter(|s| !s.is_empty()).map(str::to_string),
    };
    let comm = ps.comm.trim();
    if !comm.is_empty() && !is_generic_thread_name(comm) {
        return Some(comm.to_string());
    }
    if let Some(exe) = executable_from_args(&ps.args) {
        return Some(exe.to_string());
    }
    if !comm.is_empty() {
        return Some(comm.to_string());
    }
    ss_name.filter(|s| !s.is_empty()).map(str::to_string)
}

fn is_generic_thread_name(name: &str) -> bool {
    name == "MainThread"
        || name.contains(' ')
        || name.starts_with("tokio-runtime")
        || name.starts_with("ThreadPool")
        || name.starts_with("async-std")
        || name.starts_with("pool-")
}

fn executable_from_args(args: &str) -> Option<&str> {
    let first = args.split_whitespace().next()?;
    let base = first.rsplit('/').next().unwrap_or(first);
    let trimmed = base.trim_end_matches(':');
    (!trimmed.is_empty()).then_some(trimmed)
}

fn next_token(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.find(char::is_whitespace) {
        Some(ix) => Some((&trimmed[..ix], &trimmed[ix..])),
        None => Some((trimmed, "")),
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn ago(secs: u64) -> String {
    if secs < 60 {
        "just now".into()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else {
        format!("{}h ago", secs / 3600)
    }
}

#[cfg(test)]
mod tests {
    use super::parse_ports;

    #[test]
    fn parses_ipv4_ipv6_missing_users_and_resolves_mainthread() {
        let ss = "\
LISTEN 0 511 127.0.0.1:40983 0.0.0.0:* users:((\"MainThread\",pid=1486827,fd=49))
LISTEN 0 4096 0.0.0.0:22 0.0.0.0:*
LISTEN 0 4096 [::]:22 [::]:*
LISTEN 0 4096 [::1]:631 [::]:*
LISTEN 0 511 127.0.0.1:5173 0.0.0.0:* users:((\"node\",pid=3567234,fd=22))
LISTEN 0 4096 [fd7a:115c:a1e0::593b:b222]%tailscale0:57021 [::]:*
";
        let ps = "\
1486827 joel     MainThread      /home/joel/.orca/bin/node /home/joel/orcad.js --port 40983
3567234 joel     node            node /app/node_modules/.bin/vite dev
";

        let ports = parse_ports(ss, ps);
        assert_eq!(ports.len(), 6);

        assert_eq!(ports[0].port, 22);
        assert_eq!(ports[0].address, "0.0.0.0");
        assert!(ports[0].system);
        assert_eq!(ports[0].pid, None);
        assert_eq!(ports[0].owner, None);

        assert_eq!(ports[1].port, 22);
        assert_eq!(ports[1].address, "[::]");
        assert!(ports[1].system);

        assert_eq!(ports[2].port, 631);
        assert_eq!(ports[2].address, "[::1]");
        assert!(ports[2].system);

        assert_eq!(ports[3].port, 5173);
        assert_eq!(ports[3].address, "127.0.0.1");
        assert!(!ports[3].system);
        assert_eq!(ports[3].pid, Some(3567234));
        assert_eq!(ports[3].owner.as_deref(), Some("joel"));
        assert_eq!(ports[3].process.as_deref(), Some("node"));
        assert_eq!(
            ports[3].command.as_deref(),
            Some("node /app/node_modules/.bin/vite dev")
        );

        assert_eq!(ports[4].port, 40983);
        assert_eq!(ports[4].process.as_deref(), Some("node"));
        assert_eq!(ports[4].owner.as_deref(), Some("joel"));
        assert_eq!(
            ports[4].command.as_deref(),
            Some("/home/joel/.orca/bin/node /home/joel/orcad.js --port 40983")
        );

        assert_eq!(ports[5].port, 57021);
        assert_eq!(ports[5].address, "[fd7a:115c:a1e0::593b:b222]%tailscale0");
        assert!(ports[5].system);
    }

    #[test]
    fn parses_multiple_listeners_dedups_same_pid_and_handles_spaced_comm() {
        let ss = "\
LISTEN 0 128 0.0.0.0:8080 0.0.0.0:* users:((\"worker\",pid=101,fd=6),(\"worker\",pid=101,fd=7),(\"worker\",pid=102,fd=6))
LISTEN 0 128 0.0.0.0:49152 0.0.0.0:* users:((\"GUI Thread\",pid=200,fd=18))
";
        let ps = "\
  101 alice    worker          /usr/sbin/nginx -g daemon off;
  102 bob      worker          /usr/sbin/nginx -g daemon off;
  200 joel     GUI Thread      /opt/resolve/bin/resolve
";

        let ports = parse_ports(ss, ps);
        assert_eq!(ports.len(), 3);

        assert_eq!(ports[0].port, 8080);
        assert_eq!(ports[0].pid, Some(101));
        assert_eq!(ports[0].owner.as_deref(), Some("alice"));
        assert_eq!(ports[0].process.as_deref(), Some("worker"));

        assert_eq!(ports[1].port, 8080);
        assert_eq!(ports[1].pid, Some(102));
        assert_eq!(ports[1].owner.as_deref(), Some("bob"));

        assert_eq!(ports[2].port, 49152);
        assert_eq!(ports[2].pid, Some(200));
        assert_eq!(ports[2].process.as_deref(), Some("resolve"));
        assert_eq!(
            ports[2].command.as_deref(),
            Some("/opt/resolve/bin/resolve")
        );
    }

    #[test]
    fn ignores_non_listen_and_missing_ps_pid_cleanly() {
        let ss = "\
State  Recv-Q Send-Q Local Address:Port Peer Address:Port Process
ESTAB  0      0      127.0.0.1:4000     127.0.0.1:51234
LISTEN 0      128    127.0.0.1:3000     0.0.0.0:* users:((\"bun\",pid=9999,fd=9))
";
        let ports = parse_ports(ss, "");
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].port, 3000);
        assert_eq!(ports[0].pid, Some(9999));
        assert_eq!(ports[0].owner, None);
        assert_eq!(ports[0].process.as_deref(), Some("bun"));
        assert!(!ports[0].system);
    }
}
