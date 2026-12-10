//! `knaix service`: render, install, or remove OS service units and Kubernetes
//! manifests for `knaix local`, `knaix node`, `knaix device`, and `knaix pool`.
//!
//! Designed for GitOps and non-interactive DevOps automation: `knaix service print`
//! outputs clean, deterministic systemd units, launchd plists, or hardened
//! Kubernetes Deployment manifests without mutating the local host.

use crate::exit::{Code, WithCode};
use anyhow::{anyhow, Context, Result};
use clap::{Subcommand, ValueEnum};
use colored::*;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceTarget {
    /// Native local Node Runtime (`knaix local up --native --foreground`)
    Local,
    /// Self-hosted enrolled EC2/EKS/Linux node (`knaix node run` / EKS Deployment)
    Node,
    /// Hosted compute device daemon (`knaix device run`)
    Device,
    /// Account-free LAN pool coordinator (`knaix pool init --serve`)
    Pool,
}

impl ServiceTarget {
    pub fn as_str(&self) -> &'static str {
        match self {
            ServiceTarget::Local => "local",
            ServiceTarget::Node => "node",
            ServiceTarget::Device => "device",
            ServiceTarget::Pool => "pool",
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceFormat {
    /// Linux systemd system unit (/etc/systemd/system/<name>.service) for EC2/servers
    #[value(name = "systemd-system")]
    SystemdSystem,
    /// Linux systemd user unit (~/.config/systemd/user/<name>.service)
    #[value(name = "systemd-user")]
    SystemdUser,
    /// macOS launchd user agent (~/Library/LaunchAgents/com.kovalent.<name>.plist)
    Launchd,
    /// Hardened Kubernetes Deployment YAML (readOnlyRootFilesystem, non-root, probes)
    #[value(name = "k8s-deployment")]
    K8sDeployment,
}

impl ServiceFormat {
    pub fn default_for_os() -> Self {
        #[cfg(target_os = "macos")]
        {
            ServiceFormat::Launchd
        }
        #[cfg(not(target_os = "macos"))]
        {
            ServiceFormat::SystemdUser
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            ServiceFormat::SystemdSystem => "systemd-system",
            ServiceFormat::SystemdUser => "systemd-user",
            ServiceFormat::Launchd => "launchd",
            ServiceFormat::K8sDeployment => "k8s-deployment",
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum ServiceAction {
    /// Print a ready-to-use systemd unit, launchd plist, or Kubernetes Deployment YAML
    Print {
        /// Which knaix workload this service runs
        #[clap(long, value_enum, default_value_t = ServiceTarget::Local)]
        target: ServiceTarget,

        /// Output unit or manifest format
        #[clap(long, value_enum)]
        format: Option<ServiceFormat>,

        /// Service or Deployment name (defaults to knaix-<target>)
        #[clap(long)]
        name: Option<String>,

        /// System user to run under for systemd-system units (default: knaix)
        #[clap(long, default_value = "knaix")]
        user: String,

        /// Explicit KNAIX_CONFIG_DIR passed to the supervised process
        #[clap(long = "state-dir", value_name = "DIR")]
        state_dir: Option<String>,

        /// TCP port for local/k8s workloads (default: 8080)
        #[clap(long, default_value_t = 8080)]
        port: u16,

        /// Bind IP address for local/k8s workloads (default: 127.0.0.1 for host, 0.0.0.0 for k8s)
        #[clap(long, value_name = "IP")]
        bind: Option<String>,

        /// Optional model server URL for local workloads
        #[clap(long, value_name = "URL")]
        model_url: Option<String>,

        /// Optional model name for local workloads
        #[clap(short = 'm', long, value_name = "NAME")]
        model: Option<String>,

        /// Kubernetes namespace (for --format k8s-deployment)
        #[clap(long, default_value = "default")]
        namespace: String,

        /// Container image for --format k8s-deployment
        #[clap(long, default_value = "ghcr.io/kovalentai/node-runtime:latest")]
        image: String,
    },

    /// Write and enable a systemd or launchd service unit on this host
    Install {
        /// Which knaix workload this service runs
        #[clap(long, value_enum, default_value_t = ServiceTarget::Local)]
        target: ServiceTarget,

        /// Service format (systemd-system, systemd-user, or launchd)
        #[clap(long, value_enum)]
        format: Option<ServiceFormat>,

        /// Service name (defaults to knaix-<target>)
        #[clap(long)]
        name: Option<String>,

        /// System user for systemd-system units (default: knaix)
        #[clap(long, default_value = "knaix")]
        user: String,

        /// Explicit KNAIX_CONFIG_DIR passed to the supervised process
        #[clap(long = "state-dir", value_name = "DIR")]
        state_dir: Option<String>,

        /// TCP port for local workloads (default: 8080)
        #[clap(long, default_value_t = 8080)]
        port: u16,

        /// Bind IP address for local workloads (default: 127.0.0.1)
        #[clap(long, value_name = "IP")]
        bind: Option<String>,

        /// Optional model server URL for local workloads
        #[clap(long, value_name = "URL")]
        model_url: Option<String>,

        /// Optional model name for local workloads
        #[clap(short = 'm', long, value_name = "NAME")]
        model: Option<String>,
    },

    /// Disable and remove an installed systemd or launchd service unit
    Uninstall {
        /// Which knaix workload to remove
        #[clap(long, value_enum, default_value_t = ServiceTarget::Local)]
        target: ServiceTarget,

        /// Service format (systemd-system, systemd-user, or launchd)
        #[clap(long, value_enum)]
        format: Option<ServiceFormat>,

        /// Service name (defaults to knaix-<target>)
        #[clap(long)]
        name: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct ServiceSpec {
    pub target: ServiceTarget,
    pub format: ServiceFormat,
    pub name: String,
    pub user: String,
    pub config_dir: Option<String>,
    pub port: u16,
    pub bind: String,
    pub model_url: Option<String>,
    pub model: Option<String>,
    pub namespace: String,
    pub image: String,
}

fn validate_service_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(anyhow!(
            "Invalid service name '{name}'. Use ASCII letters, digits, '-', '_', or '.'."
        ))
        .coded(Code::Usage);
    }
    Ok(trimmed.to_string())
}

fn target_args(spec: &ServiceSpec) -> Vec<String> {
    match spec.target {
        ServiceTarget::Local => {
            let mut args = vec![
                "local".into(),
                "up".into(),
                "--native".into(),
                "--foreground".into(),
                "--port".into(),
                spec.port.to_string(),
                "--bind".into(),
                spec.bind.clone(),
            ];
            if let Some(ref url) = spec.model_url {
                args.push("--model-url".into());
                args.push(url.clone());
            }
            if let Some(ref model) = spec.model {
                args.push("--model".into());
                args.push(model.clone());
            }
            args
        }
        ServiceTarget::Node => vec!["node".into(), "run".into()],
        ServiceTarget::Device => vec!["device".into(), "run".into()],
        ServiceTarget::Pool => vec!["pool".into(), "init".into(), "--serve".into()],
    }
}

fn quote_systemd_arg(arg: &str) -> String {
    if arg
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '='))
    {
        arg.to_string()
    } else {
        format!("\"{}\"", arg.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn render(spec: &ServiceSpec, exe: &Path) -> String {
    match spec.format {
        ServiceFormat::SystemdSystem | ServiceFormat::SystemdUser => render_systemd(spec, exe),
        ServiceFormat::Launchd => render_launchd(spec, exe),
        ServiceFormat::K8sDeployment => render_k8s_deployment(spec),
    }
}

fn render_systemd(spec: &ServiceSpec, exe: &Path) -> String {
    let exe_q = quote_systemd_arg(&exe.display().to_string());
    let args = target_args(spec)
        .iter()
        .map(|a| quote_systemd_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let mut env_lines = String::new();
    env_lines.push_str("Environment=KNAIX_NO_UPDATE_CHECK=1\n");
    if let Some(ref cfg) = spec.config_dir {
        env_lines.push_str(&format!(
            "Environment=KNAIX_CONFIG_DIR={}\n",
            quote_systemd_arg(cfg)
        ));
    }

    if spec.format == ServiceFormat::SystemdSystem {
        let state_dir = spec.name.clone();
        format!(
            "[Unit]\n\
Description=Kovalent Knaix {target} service ({name})\n\
After=network-online.target\n\
Wants=network-online.target\n\
\n\
[Service]\n\
Type=simple\n\
User={user}\n\
Group={user}\n\
StateDirectory={state_dir}\n\
{env_lines}\
ExecStart={exe_q} {args}\n\
Restart=on-failure\n\
RestartSec=5\n\
KillSignal=SIGTERM\n\
TimeoutStopSec=30\n\
LimitNOFILE=65536\n\
NoNewPrivileges=yes\n\
StandardOutput=journal\n\
StandardError=journal\n\
\n\
[Install]\n\
WantedBy=multi-user.target\n",
            target = spec.target.as_str(),
            name = spec.name,
            user = spec.user,
            state_dir = state_dir,
            env_lines = env_lines,
            exe_q = exe_q,
            args = args,
        )
    } else {
        format!(
            "[Unit]\n\
Description=Kovalent Knaix {target} user service ({name})\n\
After=network-online.target\n\
Wants=network-online.target\n\
\n\
[Service]\n\
Type=simple\n\
{env_lines}\
ExecStart={exe_q} {args}\n\
Restart=on-failure\n\
RestartSec=5\n\
KillSignal=SIGTERM\n\
TimeoutStopSec=30\n\
NoNewPrivileges=yes\n\
\n\
[Install]\n\
WantedBy=default.target\n",
            target = spec.target.as_str(),
            name = spec.name,
            env_lines = env_lines,
            exe_q = exe_q,
            args = args,
        )
    }
}

fn render_launchd(spec: &ServiceSpec, exe: &Path) -> String {
    let label = format!("com.kovalent.{}", spec.name);
    let mut prog_args = vec![xml_escape(&exe.display().to_string())];
    for a in target_args(spec) {
        prog_args.push(xml_escape(&a));
    }
    let args_xml = prog_args
        .into_iter()
        .map(|a| format!("    <string>{a}</string>"))
        .collect::<Vec<_>>()
        .join("\n");

    let mut env_xml = String::from(
        "  <key>EnvironmentVariables</key>\n  <dict>\n    <key>KNAIX_NO_UPDATE_CHECK</key>\n    <string>1</string>\n",
    );
    if let Some(ref cfg) = spec.config_dir {
        env_xml.push_str(&format!(
            "    <key>KNAIX_CONFIG_DIR</key>\n    <string>{}</string>\n",
            xml_escape(cfg)
        ));
    }
    env_xml.push_str("  </dict>\n");

    let log_dir = spec
        .config_dir
        .clone()
        .unwrap_or_else(|| "/tmp".to_string());
    let log_file = xml_escape(&format!("{log_dir}/{}.log", spec.name));

    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
  <key>Label</key>\n\
  <string>{label}</string>\n\
  <key>ProgramArguments</key>\n\
  <array>\n\
{args_xml}\n\
  </array>\n\
{env_xml}\
  <key>RunAtLoad</key>\n\
  <true/>\n\
  <key>KeepAlive</key>\n\
  <true/>\n\
  <key>ThrottleInterval</key>\n\
  <integer>10</integer>\n\
  <key>StandardOutPath</key>\n\
  <string>{log_file}</string>\n\
  <key>StandardErrorPath</key>\n\
  <string>{log_file}</string>\n\
</dict>\n\
</plist>\n",
        label = xml_escape(&label),
        args_xml = args_xml,
        env_xml = env_xml,
        log_file = log_file,
    )
}

fn render_k8s_deployment(spec: &ServiceSpec) -> String {
    let mut extra_env = String::new();
    if let Some(ref url) = spec.model_url {
        extra_env.push_str(&format!(
            "            - name: LLAMA_SERVER_URL\n              value: \"{}\"\n",
            url.replace('"', "\\\"")
        ));
    }
    if let Some(ref model) = spec.model {
        extra_env.push_str(&format!(
            "            - name: LLAMA_MODEL_ID\n              value: \"{}\"\n",
            model.replace('"', "\\\"")
        ));
    }
    if spec.target == ServiceTarget::Node {
        return format!(
            "apiVersion: apps/v1\n\
kind: Deployment\n\
metadata:\n\
  name: {name}\n\
  namespace: {namespace}\n\
  labels:\n\
    app.kubernetes.io/name: {name}\n\
    app.kubernetes.io/part-of: kovalent\n\
spec:\n\
  replicas: 1\n\
  strategy:\n\
    type: Recreate\n\
  selector:\n\
    matchLabels:\n\
      app.kubernetes.io/name: {name}\n\
  template:\n\
    metadata:\n\
      labels:\n\
        app.kubernetes.io/name: {name}\n\
    spec:\n\
      terminationGracePeriodSeconds: 30\n\
      securityContext:\n\
        runAsNonRoot: true\n\
        runAsUser: 1000\n\
        fsGroup: 1000\n\
        seccompProfile:\n\
          type: RuntimeDefault\n\
      initContainers:\n\
        - name: knaix-enroll\n\
          image: ghcr.io/kovalentai/knaix-cli:latest\n\
          imagePullPolicy: IfNotPresent\n\
          securityContext:\n\
            allowPrivilegeEscalation: false\n\
            readOnlyRootFilesystem: true\n\
            capabilities:\n\
              drop: [\"ALL\"]\n\
          command:\n\
            - knaix\n\
            - node\n\
            - enroll\n\
            - --token-file\n\
            - /var/run/secrets/knaix/token\n\
            - --runtime\n\
            - eks\n\
            - --tailscale\n\
            - sidecar\n\
            - --port\n\
            - \"{port}\"\n\
            - --if-not-enrolled\n\
            - --write-env\n\
            - /var/run/knaix/node.env\n\
          env:\n\
            - name: KNAIX_CONFIG_DIR\n\
              value: /var/run/knaix\n\
            - name: KNAIX_NO_UPDATE_CHECK\n\
              value: \"1\"\n\
          volumeMounts:\n\
            - name: enrollment-token\n\
              mountPath: /var/run/secrets/knaix\n\
              readOnly: true\n\
            - name: run\n\
              mountPath: /var/run/knaix\n\
            - name: tmp\n\
              mountPath: /tmp\n\
      containers:\n\
        - name: node-runtime\n\
          image: {image}\n\
          imagePullPolicy: IfNotPresent\n\
          securityContext:\n\
            allowPrivilegeEscalation: false\n\
            readOnlyRootFilesystem: true\n\
            capabilities:\n\
              drop: [\"ALL\"]\n\
          ports:\n\
            - name: http\n\
              containerPort: {port}\n\
          env:\n\
            - name: BIND_HOST\n\
              value: \"{bind}\"\n\
            - name: PORT\n\
              value: \"{port}\"\n\
            - name: DATA_DIR\n\
              value: /var/lib/knaix/data\n\
            - name: KNAIX_CONFIG_DIR\n\
              value: /var/run/knaix\n\
            - name: KNAIX_NO_UPDATE_CHECK\n\
              value: \"1\"\n\
{extra_env}\
          readinessProbe:\n\
            httpGet:\n\
              path: /health\n\
              port: http\n\
            initialDelaySeconds: 5\n\
            periodSeconds: 10\n\
          livenessProbe:\n\
            httpGet:\n\
              path: /health?probe=liveness\n\
              port: http\n\
            initialDelaySeconds: 15\n\
            periodSeconds: 20\n\
          volumeMounts:\n\
            - name: data\n\
              mountPath: /var/lib/knaix/data\n\
            - name: run\n\
              mountPath: /var/run/knaix\n\
            - name: tmp\n\
              mountPath: /tmp\n\
        - name: knaix-heartbeat\n\
          image: ghcr.io/kovalentai/knaix-cli:latest\n\
          imagePullPolicy: IfNotPresent\n\
          securityContext:\n\
            allowPrivilegeEscalation: false\n\
            readOnlyRootFilesystem: true\n\
            capabilities:\n\
              drop: [\"ALL\"]\n\
          command:\n\
            - knaix\n\
            - node\n\
            - run\n\
            - --interval\n\
            - \"30\"\n\
          env:\n\
            - name: KNAIX_CONFIG_DIR\n\
              value: /var/run/knaix\n\
            - name: KNAIX_NO_UPDATE_CHECK\n\
              value: \"1\"\n\
          volumeMounts:\n\
            - name: run\n\
              mountPath: /var/run/knaix\n\
            - name: tmp\n\
              mountPath: /tmp\n\
      volumes:\n\
        - name: data\n\
          persistentVolumeClaim:\n\
            claimName: {name}-data\n\
        - name: run\n\
          emptyDir: {{}}\n\
        - name: tmp\n\
          emptyDir: {{}}\n\
        - name: enrollment-token\n\
          secret:\n\
            secretName: {name}-enrollment\n\
            defaultMode: 256\n",
            name = spec.name,
            namespace = spec.namespace,
            image = spec.image,
            port = spec.port,
            bind = spec.bind,
            extra_env = extra_env,
        );
    }
    format!(
        "apiVersion: apps/v1\n\
kind: Deployment\n\
metadata:\n\
  name: {name}\n\
  namespace: {namespace}\n\
  labels:\n\
    app.kubernetes.io/name: {name}\n\
    app.kubernetes.io/part-of: kovalent\n\
spec:\n\
  replicas: 1\n\
  strategy:\n\
    type: Recreate\n\
  selector:\n\
    matchLabels:\n\
      app.kubernetes.io/name: {name}\n\
  template:\n\
    metadata:\n\
      labels:\n\
        app.kubernetes.io/name: {name}\n\
    spec:\n\
      terminationGracePeriodSeconds: 30\n\
      securityContext:\n\
        runAsNonRoot: true\n\
        runAsUser: 1000\n\
        fsGroup: 1000\n\
        seccompProfile:\n\
          type: RuntimeDefault\n\
      containers:\n\
        - name: node-runtime\n\
          image: {image}\n\
          imagePullPolicy: IfNotPresent\n\
          securityContext:\n\
            allowPrivilegeEscalation: false\n\
            readOnlyRootFilesystem: true\n\
            capabilities:\n\
              drop: [\"ALL\"]\n\
          ports:\n\
            - name: http\n\
              containerPort: {port}\n\
          env:\n\
            - name: BIND_HOST\n\
              value: \"{bind}\"\n\
            - name: PORT\n\
              value: \"{port}\"\n\
            - name: DATA_DIR\n\
              value: /var/lib/knaix/data\n\
            - name: KNAIX_CONFIG_DIR\n\
              value: /var/run/knaix\n\
            - name: KNAIX_NO_UPDATE_CHECK\n\
              value: \"1\"\n\
{extra_env}\
          readinessProbe:\n\
            httpGet:\n\
              path: /health\n\
              port: http\n\
            initialDelaySeconds: 5\n\
            periodSeconds: 10\n\
          livenessProbe:\n\
            httpGet:\n\
              path: /health?probe=liveness\n\
              port: http\n\
            initialDelaySeconds: 15\n\
            periodSeconds: 20\n\
          volumeMounts:\n\
            - name: data\n\
              mountPath: /var/lib/knaix/data\n\
            - name: run\n\
              mountPath: /var/run/knaix\n\
            - name: tmp\n\
              mountPath: /tmp\n\
      volumes:\n\
        - name: data\n\
          persistentVolumeClaim:\n\
            claimName: {name}-data\n\
        - name: run\n\
          emptyDir: {{}}\n\
        - name: tmp\n\
          emptyDir: {{}}\n",
        name = spec.name,
        namespace = spec.namespace,
        image = spec.image,
        port = spec.port,
        bind = spec.bind,
        extra_env = extra_env,
    )
}

fn unit_destination(format: ServiceFormat, name: &str) -> Result<PathBuf> {
    match format {
        ServiceFormat::SystemdSystem => Ok(PathBuf::from(format!("/etc/systemd/system/{name}.service"))),
        ServiceFormat::SystemdUser => {
            let base = std::env::var_os("XDG_CONFIG_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| crate::config::home().map(|h| h.join(".config")))
                .context("Could not locate home or XDG_CONFIG_HOME directory.")?;
            Ok(base.join("systemd/user").join(format!("{name}.service")))
        }
        ServiceFormat::Launchd => {
            let home = crate::config::home().context("Could not locate home directory.")?;
            Ok(home
                .join("Library/LaunchAgents")
                .join(format!("com.kovalent.{name}.plist")))
        }
        ServiceFormat::K8sDeployment => Err(anyhow!(
            "Kubernetes manifests are not installed locally. Pipe 'knaix service print --format k8s-deployment' into 'kubectl apply -f -'."
        ))
        .coded(Code::Usage),
    }
}

pub fn dispatch(action: ServiceAction, json: bool) -> Result<()> {
    match action {
        ServiceAction::Print {
            target,
            format,
            name,
            user,
            state_dir,
            port,
            bind,
            model_url,
            model,
            namespace,
            image,
        } => {
            let fmt = format.unwrap_or_else(ServiceFormat::default_for_os);
            let default_name = format!("knaix-{}", target.as_str());
            let name = validate_service_name(name.as_deref().unwrap_or(&default_name))?;
            let bind_raw = bind.unwrap_or_else(|| {
                if fmt == ServiceFormat::K8sDeployment {
                    "0.0.0.0".to_string()
                } else {
                    "127.0.0.1".to_string()
                }
            });
            let bind = crate::local::native::validate_bind_host(&bind_raw)?;
            let spec = ServiceSpec {
                target,
                format: fmt,
                name,
                user,
                config_dir: state_dir,
                port,
                bind,
                model_url,
                model,
                namespace,
                image,
            };
            let exe = crate::device::service::service_exe()
                .unwrap_or(PathBuf::from("/usr/local/bin/knaix"));
            let content = render(&spec, &exe);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "name": spec.name,
                        "target": spec.target.as_str(),
                        "format": spec.format.as_str(),
                        "content": content,
                    }))?
                );
            } else {
                print!("{content}");
            }
            Ok(())
        }
        ServiceAction::Install {
            target,
            format,
            name,
            user,
            state_dir,
            port,
            bind,
            model_url,
            model,
        } => {
            let fmt = format.unwrap_or_else(ServiceFormat::default_for_os);
            let default_name = format!("knaix-{}", target.as_str());
            let name = validate_service_name(name.as_deref().unwrap_or(&default_name))?;
            let bind =
                crate::local::native::validate_bind_host(bind.as_deref().unwrap_or("127.0.0.1"))?;
            let dest = unit_destination(fmt, &name)?;
            let spec = ServiceSpec {
                target,
                format: fmt,
                name: name.clone(),
                user,
                config_dir: state_dir,
                port,
                bind,
                model_url,
                model,
                namespace: "default".into(),
                image: String::new(),
            };
            let exe = crate::device::service::service_exe()
                .unwrap_or(PathBuf::from("/usr/local/bin/knaix"));
            let content = render(&spec, &exe);

            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).context(
                    "Could not create unit directory (run with sudo for system-wide units)",
                )?;
            }
            std::fs::write(&dest, content.as_bytes())
                .context("Could not write service unit (run with sudo for system-wide units)")?;

            // Best-effort daemon reload so operators can immediately start/enable it.
            match fmt {
                ServiceFormat::SystemdSystem => {
                    let _ = Command::new("systemctl").arg("daemon-reload").status();
                }
                ServiceFormat::SystemdUser => {
                    let _ = Command::new("systemctl")
                        .args(["--user", "daemon-reload"])
                        .status();
                }
                ServiceFormat::Launchd | ServiceFormat::K8sDeployment => {}
            }

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "installed": true,
                        "name": name,
                        "format": fmt.as_str(),
                        "path": dest.display().to_string(),
                    }))?
                );
            } else {
                println!(
                    "{} Installed {} unit at {}",
                    "✓".green(),
                    fmt.as_str().cyan(),
                    dest.display().to_string().bold()
                );
            }
            Ok(())
        }
        ServiceAction::Uninstall {
            target,
            format,
            name,
        } => {
            let fmt = format.unwrap_or_else(ServiceFormat::default_for_os);
            let default_name = format!("knaix-{}", target.as_str());
            let name = validate_service_name(name.as_deref().unwrap_or(&default_name))?;
            let dest = unit_destination(fmt, &name)?;
            let existed = dest.exists();
            if existed {
                std::fs::remove_file(&dest).context("Could not remove service unit file")?;
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "uninstalled": true,
                        "existed": existed,
                        "name": name,
                        "format": fmt.as_str(),
                        "path": dest.display().to_string(),
                    }))?
                );
            } else if existed {
                println!(
                    "{} Removed service unit {}",
                    "✓".green(),
                    dest.display().to_string().bold()
                );
            } else {
                println!("{} No unit found at {}.", "Info:".blue(), dest.display());
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec(format: ServiceFormat, target: ServiceTarget) -> ServiceSpec {
        ServiceSpec {
            target,
            format,
            name: "knaix-local".into(),
            user: "knaix".into(),
            config_dir: Some("/var/lib/knaix".into()),
            port: 8080,
            bind: if format == ServiceFormat::K8sDeployment {
                "0.0.0.0".into()
            } else {
                "127.0.0.1".into()
            },
            model_url: Some("http://127.0.0.1:11434/v1".into()),
            model: Some("qwen2.5:14b".into()),
            namespace: "ai-mesh".into(),
            image: "ghcr.io/kovalentai/node-runtime:v0.11.0".into(),
        }
    }

    #[test]
    fn renders_systemd_system_user_launchd_and_k8s_units() {
        let exe = Path::new("/usr/local/bin/knaix");

        let sys = render(
            &sample_spec(ServiceFormat::SystemdSystem, ServiceTarget::Local),
            exe,
        );
        assert!(sys.contains("User=knaix"));
        assert!(sys.contains("Type=simple"));
        assert!(sys.contains("KillSignal=SIGTERM"));
        assert!(sys.contains("Environment=KNAIX_CONFIG_DIR=/var/lib/knaix"));
        assert!(sys.contains("local up --native --foreground --port 8080 --bind 127.0.0.1"));
        assert!(sys.contains("WantedBy=multi-user.target"));

        let usr = render(
            &sample_spec(ServiceFormat::SystemdUser, ServiceTarget::Device),
            exe,
        );
        assert!(usr.contains("device run"));
        assert!(usr.contains("WantedBy=default.target"));

        let plist = render(
            &sample_spec(ServiceFormat::Launchd, ServiceTarget::Pool),
            exe,
        );
        assert!(plist.contains("<string>com.kovalent.knaix-local</string>"));
        assert!(plist.contains("<string>pool</string>"));
        assert!(plist.contains("<string>--serve</string>"));

        let k8s = render(
            &sample_spec(ServiceFormat::K8sDeployment, ServiceTarget::Local),
            exe,
        );
        assert!(k8s.contains("kind: Deployment"));
        assert!(k8s.contains("namespace: ai-mesh"));
        assert!(k8s.contains("readOnlyRootFilesystem: true"));
        assert!(k8s.contains("runAsNonRoot: true"));
        assert!(k8s.contains("path: /health?probe=liveness"));

        let node_sys = render(
            &sample_spec(ServiceFormat::SystemdSystem, ServiceTarget::Node),
            exe,
        );
        assert!(node_sys.contains("ExecStart=/usr/local/bin/knaix node run"));
        assert!(node_sys.contains("KillSignal=SIGTERM"));

        let node_k8s = render(
            &sample_spec(ServiceFormat::K8sDeployment, ServiceTarget::Node),
            exe,
        );
        assert!(node_k8s.contains("initContainers:"));
        assert!(node_k8s.contains("name: knaix-enroll"));
        assert!(node_k8s.contains("--if-not-enrolled"));
        assert!(node_k8s.contains("name: knaix-heartbeat"));
        assert!(node_k8s.contains("secretName: knaix-local-enrollment"));
    }

    #[test]
    fn validates_service_names_and_rejects_k8s_install() {
        assert!(validate_service_name("knaix-local").is_ok());
        assert!(validate_service_name("bad/name").is_err());
        assert!(validate_service_name("  ").is_err());
        assert!(unit_destination(ServiceFormat::K8sDeployment, "knaix-local").is_err());
        assert_eq!(ServiceFormat::SystemdSystem.as_str(), "systemd-system");
        assert_eq!(ServiceFormat::SystemdUser.as_str(), "systemd-user");
        assert_eq!(ServiceFormat::Launchd.as_str(), "launchd");
        assert_eq!(ServiceFormat::K8sDeployment.as_str(), "k8s-deployment");
        let _ = ServiceFormat::default_for_os();

        let _home = crate::config::ScratchHome::new();
        assert!(
            unit_destination(ServiceFormat::SystemdSystem, "knaix-local")
                .unwrap()
                .ends_with("knaix-local.service")
        );
        assert!(unit_destination(ServiceFormat::SystemdUser, "knaix-local")
            .unwrap()
            .ends_with("knaix-local.service"));
        assert!(unit_destination(ServiceFormat::Launchd, "knaix-local")
            .unwrap()
            .ends_with("com.kovalent.knaix-local.plist"));

        // Exercise launchd without config_dir and dispatch print/install/uninstall in text mode.
        let mut no_cfg = sample_spec(ServiceFormat::Launchd, ServiceTarget::Local);
        no_cfg.config_dir = None;
        let plist = render(&no_cfg, Path::new("/usr/local/bin/knaix"));
        assert!(plist.contains("/tmp/knaix-local.log"));

        dispatch(
            ServiceAction::Print {
                target: ServiceTarget::Local,
                format: None,
                name: None,
                user: "knaix".into(),
                state_dir: None,
                port: 8080,
                bind: None,
                model_url: None,
                model: None,
                namespace: "default".into(),
                image: "ghcr.io/kovalentai/node-runtime:latest".into(),
            },
            false,
        )
        .unwrap();

        dispatch(
            ServiceAction::Install {
                target: ServiceTarget::Local,
                format: Some(ServiceFormat::Launchd),
                name: Some("knaix-unit-test".into()),
                user: "knaix".into(),
                state_dir: None,
                port: 8080,
                bind: None,
                model_url: None,
                model: None,
            },
            false,
        )
        .unwrap();
        // Uninstall existing, then uninstall missing (both text paths).
        dispatch(
            ServiceAction::Uninstall {
                target: ServiceTarget::Local,
                format: Some(ServiceFormat::Launchd),
                name: Some("knaix-unit-test".into()),
            },
            false,
        )
        .unwrap();
        dispatch(
            ServiceAction::Uninstall {
                target: ServiceTarget::Local,
                format: Some(ServiceFormat::Launchd),
                name: Some("knaix-unit-test".into()),
            },
            false,
        )
        .unwrap();
    }
}
