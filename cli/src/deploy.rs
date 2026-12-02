use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::config::Conf;

#[derive(Deserialize)]
pub struct ProjectConf {
    pub app: AppConf,
    pub build: BuildConf,
    #[serde(default)]
    pub deploy: DeployConf,
}

#[derive(Deserialize)]
pub struct AppConf {
    pub name: String,
}

#[derive(Deserialize)]
pub struct BuildConf {
    pub commands: Vec<String>,
    pub image: String,
    /// ssh -L specs (`localport:host:port`) opened toward the deploy target during builds
    #[serde(default)]
    pub tunnels: Vec<String>,
}

#[derive(Deserialize, Default)]
pub struct DeployConf {
    pub target: Option<String>,
    pub health: Option<HealthConf>,
    #[serde(default)]
    pub run: RunConf,
}

#[derive(Deserialize)]
pub struct HealthConf {
    pub url: String,
    #[serde(default = "default_health_timeout")]
    pub timeout_secs: u64,
}

fn default_health_timeout() -> u64 {
    30
}

#[derive(Deserialize)]
pub struct RunConf {
    pub net: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub env_file: Option<String>,
    #[serde(default = "default_restart")]
    pub restart: String,
    #[serde(default)]
    pub ports: Vec<String>,
    #[serde(default)]
    pub volumes: Vec<String>,
    #[serde(default)]
    pub extra_args: Vec<String>,
    #[serde(default)]
    pub cmd: Vec<String>,
}

impl Default for RunConf {
    fn default() -> Self {
        toml::from_str("").unwrap()
    }
}

fn default_restart() -> String {
    "always".into()
}

fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

struct SshHost {
    user_host: String,
    port: Option<u16>,
}

impl SshHost {
    fn parse(s: &str) -> Result<SshHost> {
        match s.rsplit_once(':') {
            Some((uh, port)) => Ok(SshHost {
                user_host: uh.to_string(),
                port: Some(port.parse().context("invalid ssh port")?),
            }),
            None => Ok(SshHost { user_host: s.to_string(), port: None }),
        }
    }

    fn ssh_args(&self, forward_agent: bool) -> Vec<String> {
        let mut args: Vec<String> = SSH_MUX_OPTS.split(' ').map(Into::into).collect();
        if let Some(p) = self.port {
            args.extend(["-p".into(), p.to_string()]);
        }
        if forward_agent {
            args.push("-A".into());
        }
        args.push(self.user_host.clone());
        args
    }

}

enum Runner {
    Local(PathBuf),
    Remote { host: SshHost, forward_agent: bool },
}

impl Runner {
    /// Runs `script` with stdio inherited so output streams live.
    fn run(&self, script: &str) -> Result<()> {
        let status = match self {
            Runner::Local(dir) => {
                Command::new("bash").arg("-c").arg(script).current_dir(dir).status()?
            }
            Runner::Remote { host, forward_agent } => Command::new("ssh")
                .args(host.ssh_args(*forward_agent))
                .arg("-t")
                .arg("--")
                .arg(format!("exec \"$SHELL\" -ilc {}", shq(script)))
                .status()?,
        };
        if !status.success() {
            bail!("command failed with {}", status);
        }
        Ok(())
    }

    /// Runs a POSIX `script` and captures stdout (no tty, no login shell).
    fn output(&self, script: &str) -> Result<String> {
        let out = match self {
            Runner::Local(dir) => Command::new("sh").arg("-c").arg(script).current_dir(dir).output()?,
            Runner::Remote { host, .. } => {
                Command::new("ssh").args(host.ssh_args(false)).arg("--").arg(script).output()?
            }
        };
        if !out.status.success() {
            bail!("command failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").arg("-C").arg(root).args(args).output()?;
    if !out.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn find_project_conf() -> Result<(ProjectConf, PathBuf)> {
    let mut dir = std::env::current_dir()?;
    loop {
        let candidate = dir.join(".phost.toml");
        if candidate.is_file() {
            let pc = toml::from_str(&std::fs::read_to_string(&candidate)?)
                .context("Error parsing .phost.toml")?;
            return Ok((pc, dir));
        }
        if !dir.pop() {
            bail!("No .phost.toml found in this directory or any parent");
        }
    }
}

struct GitState {
    branch: String,
    sha: String,
    dirty: bool,
}

fn preflight(root: &Path, push: bool, allow_dirty: bool) -> Result<GitState> {
    let dirty = !git(root, &["status", "--porcelain", "--untracked-files=no"])?.is_empty();
    if dirty && !allow_dirty {
        bail!("tracked files have uncommitted changes; commit or stash first");
    }

    let branch = git(root, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if branch == "HEAD" && !allow_dirty {
        bail!("detached HEAD; check out a branch first");
    }
    let sha = git(root, &["rev-parse", "HEAD"])?;

    if !allow_dirty {
        git(root, &["fetch", "--quiet"]).context("git fetch failed")?;

        if push {
            let status = Command::new("git").arg("-C").arg(root).arg("push").status()?;
            if !status.success() {
                bail!("git push failed");
            }
        }

        let upstream = git(root, &["rev-parse", "@{u}"])
            .context("no upstream configured for this branch")?;
        if upstream != sha {
            bail!("HEAD is not pushed to upstream; `git push` first or re-run with --push");
        }
    }

    Ok(GitState { branch, sha, dirty })
}

const SSH_MUX_OPTS: &str = "-o ControlMaster=auto -o ControlPath=~/.ssh/phost-%C -o ControlPersist=10m";

/// Pushes a snapshot commit of HEAD + all changes to tracked files (staged new files included,
/// untracked files excluded) to the builder's repo and returns its sha.  Leaves the local index,
/// worktree, and refs untouched.
fn sync_dirty_tree(root: &Path, builder: &SshHost, relpath: &str, head: &str) -> Result<String> {
    let untracked = git(root, &["ls-files", "--others", "--exclude-standard"])?;
    if !untracked.is_empty() {
        println!(
            "[sync] ignoring {} untracked file(s); `git add` them to include in the build",
            untracked.lines().count()
        );
    }

    let stash = git(root, &["stash", "create"])?;
    let sha = if stash.is_empty() { head.to_string() } else { stash };
    let port = builder.port.map(|p| format!(":{p}")).unwrap_or_default();
    let url = format!("ssh://{}{port}/~/{relpath}", builder.user_host);
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .env("GIT_SSH_COMMAND", format!("ssh {SSH_MUX_OPTS}"))
        .args(["push", "--quiet", "--force", &url, &format!("{sha}:refs/phost/dirty")])
        .status()?;
    if !status.success() {
        bail!("failed to push working tree snapshot to builder");
    }
    Ok(sha)
}

fn tunnel_clause(tunnels: &[String], target: &SshHost) -> String {
    if tunnels.is_empty() {
        return String::new();
    }

    let mut s = String::from(
        "TUNNEL_PIDS=\"\"\n\
         cleanup_tunnels() { [ -n \"$TUNNEL_PIDS\" ] && eval \"kill $TUNNEL_PIDS\" 2>/dev/null || true; }\n\
         trap cleanup_tunnels EXIT\n",
    );
    let port_flag = target.port.map(|p| format!(" -p {p}")).unwrap_or_default();
    for spec in tunnels {
        let lport = spec.split(':').next().unwrap();
        s.push_str(&format!(
            r#"if nc -z -w 1 127.0.0.1 {lport} >/dev/null 2>&1; then
  echo '[tunnel] port {lport} already in use; assuming {spec} is available'
else
  echo '[tunnel] opening {spec} via {dest}'
  ssh -N -o BatchMode=yes -o ExitOnForwardFailure=yes{port_flag} -L {spec_q} {dest_q} &
  TUNNEL_PIDS="$TUNNEL_PIDS $!"
  I=0
  until nc -z -w 1 127.0.0.1 {lport} >/dev/null 2>&1; do
    I=$((I+1))
    if [ "$I" -ge 20 ]; then echo 'tunnel {spec} failed to open' >&2; exit 1; fi
    sleep 0.5
  done
fi
"#,
            dest = target.user_host,
            spec_q = shq(spec),
            dest_q = shq(&target.user_host),
        ));
    }
    s
}

fn build_script(
    pc: &ProjectConf,
    git_state: &GitState,
    relpath: &str,
    tag: &str,
    remote: bool,
    synced_sha: Option<&str>,
    target: &SshHost,
) -> String {
    let mut script = String::from("set -e\n");
    if remote {
        script.push_str(&format!(
            r#"cd "$HOME"/{relpath}
if [ -n "$(git status --porcelain --untracked-files=no)" ]; then echo 'builder has uncommitted changes to tracked files' >&2; exit 1; fi
"#,
            relpath = shq(relpath),
        ));
        match synced_sha {
            Some(sha) => script.push_str(&format!("git checkout --quiet --detach {sha}\n")),
            None => script.push_str(&format!(
                r#"git fetch --quiet
git checkout --quiet {branch}
git merge --ff-only --quiet origin/{branch}
if [ "$(git rev-parse HEAD)" != "{sha}" ]; then echo 'builder HEAD does not match pushed sha' >&2; exit 1; fi
"#,
                branch = shq(&git_state.branch),
                sha = git_state.sha,
            )),
        }
    }
    script.push_str(&tunnel_clause(&pc.build.tunnels, target));
    let image = shq(&pc.build.image);
    script.push_str(&format!(
        "PREV_ID=$(docker image inspect --format '{{{{.Id}}}}' {image} 2>/dev/null || true)\n"
    ));
    for cmd in &pc.build.commands {
        script.push_str(cmd);
        script.push('\n');
    }
    // Rebuilding moves `build.image` off the previous build, which nothing else cleans up once
    // it's untagged.
    script.push_str(&format!(
        r#"docker tag {image} {tag}
if [ -n "$PREV_ID" ] && [ "$(docker image inspect --format '{{{{len .RepoTags}}}}' "$PREV_ID" 2>/dev/null)" = "0" ]; then
  docker rmi "$PREV_ID" >/dev/null 2>&1 || true
fi
"#,
        tag = shq(tag),
    ));
    script
}

fn run_args(pc: &ProjectConf, name: &str, tag: &str) -> String {
    let run = &pc.deploy.run;
    let mut args: Vec<String> = vec![
        "-d".into(),
        "--name".into(),
        shq(name),
        "--restart".into(),
        shq(&run.restart),
    ];
    if let Some(net) = &run.net {
        args.extend(["--net".into(), shq(net)]);
    }
    for p in &run.ports {
        args.extend(["-p".into(), shq(p)]);
    }
    for (k, v) in &run.env {
        args.extend(["-e".into(), shq(&format!("{k}={v}"))]);
    }
    if run.env_file.is_some() {
        args.push(format!("--env-file \"$HOME\"/.phost/env/{name}.env"));
    }
    for v in &run.volumes {
        args.extend(["-v".into(), shq(v)]);
    }
    args.extend(run.extra_args.iter().map(|a| shq(a)));
    args.push(shq(tag));
    args.extend(run.cmd.iter().map(|c| shq(c)));
    args.join(" ")
}

fn swap_script(
    name: &str,
    repo: &str,
    tag: &str,
    run_args: &str,
    health: Option<&HealthConf>,
    rm_failed_image: bool,
) -> String {
    let wait_clause = match health {
        Some(h) => format!(
            r#"DEADLINE=$(( $(date +%s) + {timeout} ))
HEALTHY=""
while [ "$(date +%s)" -lt "$DEADLINE" ]; do
  if [ "$(docker inspect -f '{{{{.RestartCount}}}}' "$NAME" 2>/dev/null || echo 999)" != "0" ]; then break; fi
  if [ "$(docker inspect -f '{{{{.State.Running}}}}' "$NAME" 2>/dev/null)" = "true" ] \
    && curl -sf -o /dev/null --max-time 2 {url}; then HEALTHY=1; break; fi
  sleep 1
done
if [ -z "$HEALTHY" ]; then"#,
            timeout = h.timeout_secs,
            url = shq(&h.url),
        ),
        None => r#"sleep 3
RUNNING=$(docker inspect -f '{{.State.Running}}' "$NAME" 2>/dev/null || echo false)
RESTARTS=$(docker inspect -f '{{.RestartCount}}' "$NAME" 2>/dev/null || echo 999)
if [ "$RUNNING" != "true" ] || [ "$RESTARTS" != "0" ]; then"#
            .to_string(),
    };
    let rm_failed = if rm_failed_image {
        "\n  docker rmi \"$IMG\" >/dev/null 2>&1 || true"
    } else {
        ""
    };

    format!(
        r#"set -e
NAME={name}
IMG={tag}
PREV_IMG=$(docker inspect --format '{{{{.Config.Image}}}}' "$NAME" 2>/dev/null || true)
PREV_ID=$(docker inspect --format '{{{{.Image}}}}' "$NAME" 2>/dev/null || true)
docker rename "$NAME" "$NAME"-prev 2>/dev/null || true
docker stop "$NAME"-prev >/dev/null 2>&1 || true
docker run {run_args} >/dev/null
{wait_clause}
  echo '--- new container failed health check; logs: ---' >&2
  docker logs --tail 50 "$NAME" 2>&1 || true
  docker rm -f "$NAME" >/dev/null 2>&1 || true
  docker rename "$NAME"-prev "$NAME" 2>/dev/null || true
  docker start "$NAME" >/dev/null 2>&1 || true{rm_failed}
  echo 'deploy failed; previous version restored' >&2
  exit 1
fi
docker rm "$NAME"-prev >/dev/null 2>&1 || true
# Redeploying under an unchanged tag (e.g. `-dirty`) leaves the old image untagged, where the
# tag-based cleanup below can't see it.
if [ -n "$PREV_ID" ] && [ "$(docker image inspect --format '{{{{len .RepoTags}}}}' "$PREV_ID" 2>/dev/null)" = "0" ]; then
  docker rmi "$PREV_ID" >/dev/null 2>&1 || true
fi
for img in $(docker images {repo} --format '{{{{.Repository}}}}:{{{{.Tag}}}}'); do
  if [ "$img" != "$IMG" ] && [ "$img" != "$PREV_IMG" ]; then docker rmi "$img" >/dev/null 2>&1 || true; fi
done
"#,
        name = shq(name),
        tag = shq(tag),
        repo = shq(repo),
        run_args = run_args,
    )
}

/// Builder-side tag on the last image successfully deployed for a repo; its layers are the
/// dictionary that the next push is diffed against.
const BASE_TAG: &str = "phost-base";

const BASE_GC: &str = r#"CUTOFF=$(( $(date +%s) - 180*86400 ))
for img in $(docker images --format '{{.Repository}}:{{.Tag}}' | grep ':phost-base$'); do
  TAGGED=$(date -d "$(docker image inspect -f '{{json .Metadata.LastTagTime}}' "$img" | tr -d '"')" +%s 2>/dev/null || echo "$CUTOFF")
  if [ "$TAGGED" -lt "$CUTOFF" ]; then docker rmi "$img" >/dev/null 2>&1 || true; fi
done
"#;

#[derive(Debug, Default, PartialEq)]
struct PushPlan {
    /// Blobs of new-image layers the target already has, dropped from the transfer
    present: Vec<String>,
    /// Target image to read `basis` layers out of
    basis_image: Option<String>,
    /// Layer blobs held by both the builder's base image and `basis_image`, in base order
    basis: Vec<String>,
}

const IMAGE_INFO: &str = r#"docker info -f 'STORE {{.DriverStatus}}'"#;

fn plan_push(builder_info: &str, target_info: &str) -> PushPlan {
    // `docker save` only names blobs by layer diff ID, and `docker load` only tolerates blobs
    // missing for layers it already has, under the classic (non-containerd) image store.
    if [builder_info, target_info].iter().any(|i| i.contains("containerd.snapshotter")) {
        return PushPlan::default();
    }
    let layers = |prefix: &str| -> Vec<&str> {
        builder_info
            .lines()
            .find_map(|l| l.strip_prefix(prefix))
            .map(|l| l.split_whitespace().collect())
            .unwrap_or_default()
    };
    let (new, base) = (layers("NEW "), layers("BASE "));
    let images: Vec<(&str, Vec<&str>)> = target_info
        .lines()
        .filter_map(|l| l.strip_prefix("IMG "))
        .filter_map(|l| l.split_once(' '))
        .map(|(id, ls)| (id, ls.split_whitespace().collect()))
        .collect();

    // Layers are only reusable as part of an identical chain from the bottom up.
    let n_present = images
        .iter()
        .map(|(_, ls)| new.iter().zip(ls).take_while(|(a, b)| a == b).count())
        .max()
        .unwrap_or(0);
    let (present, missing) = new.split_at(n_present);
    let blob = |l: &&str| l.trim_start_matches("sha256:").to_string();

    let (basis_image, basis) = images
        .iter()
        .map(|(id, ls)| {
            let shared: Vec<&str> =
                base.iter().copied().filter(|l| ls.contains(l) && !present.contains(l)).collect();
            (*id, shared)
        })
        .max_by_key(|(_, shared)| shared.len())
        .filter(|(_, shared)| !shared.is_empty())
        .map(|(id, shared)| (Some(id.to_string()), shared.iter().map(blob).collect()))
        .unwrap_or_default();

    PushPlan {
        present: present.iter().filter(|l| !missing.contains(l)).map(blob).collect(),
        basis_image,
        basis,
    }
}

/// Writes the concatenated `basis` layer tars of `image` to `$W/basis`.
fn basis_clause(image: &str, basis: &[String]) -> String {
    let paths: Vec<String> = basis.iter().map(|b| format!("blobs/sha256/{b}")).collect();
    format!(
        r#"docker save {image} | tar -x -C "$W" {paths}
(cd "$W/blobs/sha256" && cat {blobs}) > "$W/basis"
rm -rf "$W/blobs"
"#,
        image = shq(image),
        paths = paths.join(" "),
        blobs = basis.join(" "),
    )
}

/// Ships `tag` from the builder to the target as a zstd stream of only the layers the target
/// lacks, encoded as a patch against layers of the previously deployed image when both ends
/// still hold them.
fn push_image(
    builder: &Runner,
    target_runner: &Runner,
    target: &SshHost,
    tag: &str,
    base: &str,
) -> Result<()> {
    let builder_info = builder.output(&format!(
        r#"{IMAGE_INFO}
docker image inspect -f 'NEW {{{{join .RootFS.Layers " "}}}}' {tag}
docker image inspect -f 'BASE {{{{join .RootFS.Layers " "}}}}' {base} 2>/dev/null || true"#,
        tag = shq(tag),
        base = shq(base),
    ))?;
    let target_info = target_runner.output(&format!(
        r#"{IMAGE_INFO}
docker images -q | sort -u | xargs -r docker image inspect -f 'IMG {{{{.Id}}}} {{{{join .RootFS.Layers " "}}}}' 2>/dev/null || true"#,
    ))?;
    let plan = plan_push(&builder_info, &target_info);

    const PRELUDE: &str = "set -e -o pipefail
W=$(mktemp -d /var/tmp/phost-push.XXXXXX)
trap 'rm -rf \"$W\"' EXIT
";
    let (patch_from, send_basis, recv_basis) = match &plan.basis_image {
        Some(image) => (
            " --patch-from=\"$W/basis\"",
            basis_clause(base, &plan.basis),
            basis_clause(image, &plan.basis),
        ),
        None => ("", String::new(), String::new()),
    };
    let recv = format!(
        "{PRELUDE}{recv_basis}zstd -d -q --long=31{patch_from} | docker load
"
    );
    let drop_present = if plan.present.is_empty() {
        String::new()
    } else {
        format!("(cd \"$W/new/blobs/sha256\" && rm -f {})\n", plan.present.join(" "))
    };
    let port_flag = target.port.map(|p| format!(" -p {p}")).unwrap_or_default();
    let send = format!(
        r#"{PRELUDE}mkdir "$W/new"
docker save {tag} | tar -x -C "$W/new"
{drop_present}{send_basis}tar -c -C "$W/new" . > "$W/new.tar"
zstd -q -T0 -9 --long=31{patch_from} "$W/new.tar" -o "$W/patch.zst"
echo "sending $(du -h "$W/patch.zst" | cut -f1) for $(du -h "$W/new.tar" | cut -f1) of new layers ({mode})"
ssh {SSH_MUX_OPTS}{port_flag} {dest} {recv} < "$W/patch.zst"
"#,
        tag = shq(tag),
        mode = if plan.basis_image.is_some() { "patched against previous deploy" } else { "no basis" },
        dest = shq(&target.user_host),
        recv = shq(&format!("bash -c {}", shq(&recv))),
    );
    builder.run(&format!("bash -c {}", shq(&send)))
}

pub fn deploy(conf: &Conf, push: bool, allow_dirty: bool) -> Result<()> {
    let (pc, root) = find_project_conf()?;
    let docker_conf = conf
        .docker
        .as_ref()
        .context("no [docker] section in ~/.phost/conf.toml")?;
    let builder = docker_conf
        .builder
        .as_deref()
        .context("no builder configured in [docker] section of ~/.phost/conf.toml")?;
    let target_str = pc
        .deploy
        .target
        .as_deref()
        .or(docker_conf.target.as_deref())
        .context("no deploy target configured (.phost.toml [deploy] or conf.toml [docker])")?;
    let target = SshHost::parse(target_str)?;

    if let Some(env_file) = &pc.deploy.run.env_file {
        if !root.join(env_file).is_file() {
            bail!("env_file {} not found", root.join(env_file).display());
        }
    }

    let git_state = preflight(&root, push, allow_dirty)?;
    let short_sha = format!(
        "{}{}",
        &git_state.sha[..12],
        if git_state.dirty { "-dirty" } else { "" }
    );
    let name = &pc.app.name;
    let repo = pc.build.image.split(':').next().unwrap().to_string();
    let tag = format!("{repo}:{short_sha}");

    let home = std::env::var("HOME")?;
    let relpath = root
        .strip_prefix(&home)
        .map_err(|_| anyhow::anyhow!("repo must live under $HOME for builder path mapping"))?
        .to_string_lossy()
        .to_string();

    let (build_runner, synced_sha) = if builder == "local" {
        (Runner::Local(root.clone()), None)
    } else {
        let host = SshHost::parse(builder)?;
        let synced_sha = if allow_dirty {
            Some(sync_dirty_tree(&root, &host, &relpath, &git_state.sha)?)
        } else {
            None
        };
        (Runner::Remote { host, forward_agent: docker_conf.forward_agent }, synced_sha)
    };
    let is_remote = builder != "local";

    println!("[build] {name} @ {short_sha} ({builder})");
    build_runner.run(&build_script(
        &pc,
        &git_state,
        &relpath,
        &tag,
        is_remote,
        synced_sha.as_deref(),
        &target,
    ))?;

    let swap_runner = Runner::Remote { host: SshHost::parse(target_str)?, forward_agent: false };
    let base = format!("{repo}:{BASE_TAG}");
    let drop_tag = format!("docker rmi {} >/dev/null 2>&1", shq(&tag));
    println!("\n[push] {tag} -> {target_str}");
    let pushed = push_image(&build_runner, &swap_runner, &target, &tag, &base);
    if pushed.is_err() {
        let _ = build_runner.run(&drop_tag);
    }
    pushed?;

    if let Some(env_file) = &pc.deploy.run.env_file {
        let local_path = root.join(env_file);
        swap_runner.run("mkdir -p \"$HOME\"/.phost/env")?;
        let mut scp = Command::new("scp");
        scp.args(SSH_MUX_OPTS.split(' ')).arg("-q");
        if let Some(p) = target.port {
            scp.args(["-P", &p.to_string()]);
        }
        scp.arg(&local_path).arg(format!("{}:.phost/env/{name}.env", target.user_host));
        if !scp.status()?.success() {
            bail!("scp of env_file failed");
        }
    }

    println!("\n[swap] {name} on {target_str}");
    let swapped = swap_runner.run(&swap_script(
        name,
        &repo,
        &tag,
        &run_args(&pc, name, &tag),
        pc.deploy.health.as_ref(),
        true,
    ));
    let retain = if swapped.is_ok() {
        format!("docker tag {} {}\n{BASE_GC}", shq(&tag), shq(&base))
    } else {
        String::new()
    };
    let _ = build_runner.run(&format!("{retain}{drop_tag}"));
    swapped?;

    println!("\nDeployed {name} ({tag}) to {target_str}");
    Ok(())
}

fn load_target(conf: &Conf) -> Result<(ProjectConf, String, Runner)> {
    let (pc, _root) = find_project_conf()?;
    let target_str = pc
        .deploy
        .target
        .clone()
        .or_else(|| conf.docker.as_ref().and_then(|d| d.target.clone()))
        .context("no deploy target configured (.phost.toml [deploy] or conf.toml [docker])")?;
    let runner = Runner::Remote { host: SshHost::parse(&target_str)?, forward_agent: false };
    Ok((pc, target_str, runner))
}

pub fn rollback(conf: &Conf) -> Result<()> {
    let (pc, target_str, runner) = load_target(conf)?;
    let name = &pc.app.name;
    let repo = pc.build.image.split(':').next().unwrap();

    let query = format!(
        r#"CUR=$(docker inspect --format '{{{{.Config.Image}}}}' {name} 2>/dev/null || true)
echo "CUR:$CUR"
echo "PREV:$(docker images {repo} --format '{{{{.Repository}}}}:{{{{.Tag}}}}' | grep -vx -- "$CUR" | head -1)""#,
        name = shq(name),
        repo = shq(repo),
    );
    let out = runner.output(&query)?;
    let field = |p: &str| {
        out.lines().find_map(|l| l.strip_prefix(p)).unwrap_or("").trim().to_string()
    };
    let (cur, prev) = (field("CUR:"), field("PREV:"));
    if prev.is_empty() {
        bail!("no previous image retained for {repo} on {target_str}");
    }

    println!(
        "[rollback] {name}: {} -> {prev} on {target_str}",
        if cur.is_empty() { "(not running)" } else { &cur }
    );
    runner.run(&swap_script(
        name,
        repo,
        &prev,
        &run_args(&pc, name, &prev),
        pc.deploy.health.as_ref(),
        false,
    ))?;

    println!("\nRolled back {name} to {prev}");
    Ok(())
}

pub fn status(conf: &Conf) -> Result<()> {
    let (pc, target_str, runner) = load_target(conf)?;
    let name = &pc.app.name;
    let repo = pc.build.image.split(':').next().unwrap();

    let script = format!(
        r#"docker inspect -f 'image:    {{{{.Config.Image}}}}
state:    {{{{.State.Status}}}} (restarts: {{{{.RestartCount}}}})
started:  {{{{.State.StartedAt}}}}' {name} 2>/dev/null || echo 'not deployed'
echo 'images:'
docker images {repo} --format '  {{{{.Repository}}}}:{{{{.Tag}}}}  {{{{.Size}}}}  created {{{{.CreatedSince}}}}'"#,
        name = shq(name),
        repo = shq(repo),
    );
    println!("{name} @ {target_str}");
    println!("{}", runner.output(&script)?);
    Ok(())
}

pub fn logs(conf: &Conf, follow: bool, tail: u32) -> Result<()> {
    let (pc, _, runner) = load_target(conf)?;
    runner.run(&format!(
        "docker logs --tail {tail}{} {}",
        if follow { " -f" } else { "" },
        shq(&pc.app.name)
    ))
}

#[test]
fn push_plan() {
    let builder = "STORE [[Backing Filesystem extfs]]\nNEW sha256:os sha256:node sha256:deps2 sha256:app2\nBASE sha256:os sha256:node sha256:deps1 sha256:app1";
    let target = "STORE [[Backing Filesystem extfs]]\nIMG sha256:other sha256:os sha256:x\nIMG sha256:prev sha256:os sha256:node sha256:deps1 sha256:app1\nIMG sha256:stale sha256:os sha256:node sha256:app1";
    assert_eq!(
        plan_push(builder, target),
        PushPlan {
            present: vec!["os".into(), "node".into()],
            basis_image: Some("sha256:prev".into()),
            basis: vec!["deps1".into(), "app1".into()],
        }
    );
    assert_eq!(plan_push(builder, "STORE [[Backing Filesystem extfs]]"), PushPlan::default());
    let containerd = target.replace("Backing Filesystem extfs", "driver-type io.containerd.snapshotter.v1");
    assert_eq!(plan_push(builder, &containerd), PushPlan::default());
}
