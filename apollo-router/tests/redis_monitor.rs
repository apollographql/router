//! Runs the `MONITOR` command against Redis, to check that specific commands are or are not sent.
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use fred::monitor::MonitorCommand;
use fred::prelude::*;
use fred::types::InfoKind;
use futures::StreamExt;
use futures::future::join_all;
use futures::stream::BoxStream;
use tokio::sync::RwLock;
use tokio::task::JoinSet;

/// Represents a Redis command, which includes the actual command (ie GET) and any arguments (ie key1).
#[derive(Clone, Debug)]
struct Command {
    command: String,
    args: Vec<String>,
}

impl From<MonitorCommand> for Command {
    fn from(monitor_command: MonitorCommand) -> Self {
        Self {
            command: monitor_command.command,
            args: monitor_command
                .args
                .iter()
                .map(|arg| arg.as_str_lossy().unwrap_or_default().into_owned())
                .collect(),
        }
    }
}

/// Records the commands each Redis node receives, from when [`Monitor::new`] returns until
/// [`Monitor::collect`] is called.
///
/// Every method that reads the commands panics if a node's `MONITOR` connection closed before
/// then, so a dropped connection fails the test instead of looking like no commands were sent.
pub struct Monitor {
    tasks: JoinSet<()>,
    outputs: Vec<Arc<RwLock<SingleMonitorOutput>>>,
}

impl Monitor {
    /// Starts monitoring the Redis node on each of `ports`.
    ///
    /// Returns once every node has accepted `MONITOR`. Panics if any node fails to, or takes longer
    /// than five seconds.
    pub async fn new(ports: &[&str]) -> Self {
        let connections = tokio::time::timeout(
            Duration::from_secs(5),
            join_all(ports.iter().map(|port| connect(port))),
        )
        .await
        .expect("Failed to execute MONITOR within 5sec");

        let mut tasks = JoinSet::new();
        let mut outputs = Vec::new();
        for (port, (is_replica, mut stream)) in ports.iter().zip(connections) {
            let output = Arc::new(RwLock::new(SingleMonitorOutput {
                port: port.to_string(),
                is_replica,
                commands: Vec::new(),
                closed: false,
            }));
            outputs.push(output.clone());

            tasks.spawn(async move {
                while let Some(command) = stream.next().await {
                    output.write().await.commands.push(command.into());
                }
                output.write().await.closed = true;
            });
        }

        Self { tasks, outputs }
    }

    /// Returns the commands observed so far. Monitoring continues.
    pub async fn snapshot(&self) -> MonitorOutput {
        let mut outputs = Vec::with_capacity(self.outputs.len());
        for output in &self.outputs {
            let output = output.read().await;
            assert!(
                !output.closed,
                "MONITOR connection to Redis on port {} closed unexpectedly",
                output.port
            );
            outputs.push(output.clone());
        }
        MonitorOutput(outputs)
    }

    /// Poll [`Monitor::snapshot`] until `predicate` holds. Panics if `timeout` elapses first. Prefer
    /// this over a fixed sleep before an assertion: it returns as soon as the awaited command lands
    /// and fails loudly (rather than racing a fixed margin) if it never does.
    pub async fn wait_for(&self, timeout: Duration, predicate: impl Fn(&MonitorOutput) -> bool) {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if predicate(&self.snapshot().await) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        panic!("Monitor::wait_for timed out after {timeout:?}");
    }

    /// Stops monitoring and returns every command observed.
    pub async fn collect(mut self) -> MonitorOutput {
        // Redis streams MONITOR output after it runs each command, so give the last commands a
        // moment to arrive.
        tokio::time::sleep(Duration::from_secs(1)).await;

        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}

        self.snapshot().await
    }
}

/// The collected output from a `Monitor`.
///
/// The output can be filtered to:
/// * commands which apply to a specific namespace
/// * commands which were sent to either primaries or replicas
#[derive(Clone, Debug)]
pub struct MonitorOutput(Vec<SingleMonitorOutput>);
impl From<Vec<SingleMonitorOutput>> for MonitorOutput {
    fn from(value: Vec<SingleMonitorOutput>) -> Self {
        Self(value)
    }
}

impl MonitorOutput {
    pub fn namespaced(&self, namespace: &str) -> Self {
        let mut s = self.clone();
        for monitor_output in s.0.iter_mut() {
            monitor_output.commands.retain(|command| {
                command
                    .args
                    .first()
                    .is_some_and(|arg| arg.starts_with(namespace))
            });
        }
        s
    }

    pub fn replicas(&self, is_replica: bool) -> Self {
        let s = self.clone();
        Self(
            s.0.into_iter()
                .filter(|monitor_output| monitor_output.is_replica == is_replica)
                .collect(),
        )
    }

    pub fn command_sent_to_any(&self, cmd: &str) -> bool {
        self.0.iter().any(|output| output.command_sent(cmd))
    }

    pub fn command_sent_to_all(&self, cmd: &str) -> bool {
        self.0.iter().all(|output| output.command_sent(cmd))
    }

    pub fn command_sent_to_replicas_only(&self, cmd: &str) -> bool {
        let cmd_sent_to_replica = self.replicas(true).command_sent_to_any(cmd);
        let cmd_sent_to_primary = self.replicas(false).command_sent_to_any(cmd);
        cmd_sent_to_replica && !cmd_sent_to_primary
    }

    /// Whether any monitored node saw `cmd` invoked with `arg` among its arguments. Useful for
    /// attributing an otherwise-ambiguous command (e.g. a `PING` that container health probes
    /// also emit) to a specific caller via a sentinel argument.
    pub fn command_with_arg_sent_to_any(&self, cmd: &str, arg: &str) -> bool {
        self.0
            .iter()
            .any(|output| output.command_with_arg_sent(cmd, arg))
    }

    pub fn num_nodes(&self) -> usize {
        self.0.len()
    }
}

#[derive(Clone, Debug)]
struct SingleMonitorOutput {
    port: String,
    is_replica: bool,
    commands: Vec<Command>,
    /// Whether the `MONITOR` connection ended before the monitor was collected.
    closed: bool,
}

impl SingleMonitorOutput {
    fn command_sent(&self, cmd: &str) -> bool {
        self.commands.iter().any(|command| command.command == cmd)
    }

    fn command_with_arg_sent(&self, cmd: &str, arg: &str) -> bool {
        self.commands
            .iter()
            .any(|command| command.command == cmd && command.args.iter().any(|a| a == arg))
    }
}

/// Connects to the Redis node on `port`, returning whether it is a replica and its `MONITOR`
/// stream. A standalone instance or a cluster primary is not a replica.
///
/// Each node is monitored over its own single-node connection, because fred runs `MONITOR` only
/// on a centralized configuration.
async fn connect(port: &str) -> (bool, BoxStream<'static, MonitorCommand>) {
    let config = Config::from_url_centralized(&format!("redis://127.0.0.1:{port}"))
        .expect("invalid Redis URL");

    let client = Client::new(config.clone(), None, None, None);
    client
        .init()
        .await
        .unwrap_or_else(|err| panic!("failed to connect to Redis on port {port}: {err}"));
    let replication: String = client
        .info(Some(InfoKind::Replication))
        .await
        .unwrap_or_else(|err| panic!("failed to read replication info on port {port}: {err}"));
    let _ = client.quit().await;
    let role = replication
        .lines()
        .find_map(|line| line.strip_prefix("role:"))
        .unwrap_or_else(|| panic!("no role in replication info on port {port}"));

    let stream = fred::monitor::run(config)
        .await
        .unwrap_or_else(|err| panic!("failed to run MONITOR on port {port}: {err}"));

    (role == "slave", stream.boxed())
}
