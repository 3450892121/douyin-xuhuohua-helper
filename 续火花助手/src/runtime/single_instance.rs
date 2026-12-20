use std::{
    hash::{DefaultHasher, Hash, Hasher},
    io,
    path::Path,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions},
    time::{sleep, timeout},
};
use windows::{
    core::{Owned, HSTRING},
    Win32::{
        Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HANDLE},
        System::Threading::CreateMutexW,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Auto,
    Show,
}
impl Action {
    fn bytes(self) -> &'static [u8; 4] {
        match self {
            Self::Auto => b"AUTO",
            Self::Show => b"SHOW",
        }
    }
}
pub struct Instance {
    _mutex: Owned<HANDLE>,
    pub primary: bool,
    pipe: String,
}
impl Instance {
    pub fn acquire(data: &Path) -> io::Result<Self> {
        let mut h = DefaultHasher::new();
        data.canonicalize()?
            .to_string_lossy()
            .to_lowercase()
            .hash(&mut h);
        let key = format!("DSH-Rust-{:016x}", h.finish());
        let name = HSTRING::from(format!(r"Local\{key}"));
        // Use the kernel object's lifetime, not thread ownership. Capture last error immediately.
        let (handle, primary) = unsafe {
            let handle = CreateMutexW(None, false, &name).map_err(io::Error::other)?;
            let primary = GetLastError() != ERROR_ALREADY_EXISTS;
            (Owned::new(handle), primary)
        };
        Ok(Self {
            _mutex: handle,
            primary,
            pipe: format!(r"\\.\pipe\{key}"),
        })
    }
    pub fn listener(&self) -> io::Result<Listener> {
        let server = ServerOptions::new()
            .reject_remote_clients(true)
            .first_pipe_instance(true)
            .create(&self.pipe)?;
        Ok(Listener {
            server,
            pipe: self.pipe.clone(),
        })
    }
    pub async fn signal(&self, action: Action) -> io::Result<()> {
        timeout(Duration::from_secs(15), async {
            let mut client = loop {
                match ClientOptions::new().open(&self.pipe) {
                    Ok(c) => break c,
                    Err(e) if matches!(e.raw_os_error(), Some(2 | 231)) => {
                        sleep(Duration::from_millis(50)).await
                    }
                    Err(e) => return Err(e),
                }
            };
            client.write_all(action.bytes()).await?;
            let mut ack = [0; 2];
            client.read_exact(&mut ack).await?;
            if &ack != b"OK" {
                return Err(io::Error::other("首实例未确认"));
            }
            Ok(())
        })
        .await
        .map_err(|_| io::Error::other("首实例应答超时"))?
    }
}
pub struct Listener {
    server: NamedPipeServer,
    pipe: String,
}
impl Listener {
    pub async fn listen(
        mut self,
        dispatch: impl Fn(Action) + Send + Sync + 'static,
    ) -> io::Result<()> {
        loop {
            self.server.connect().await?;
            // Keep a listening instance alive while acknowledging the previous client.
            let next = ServerOptions::new()
                .reject_remote_clients(true)
                .create(&self.pipe)?;
            let mut peer = std::mem::replace(&mut self.server, next);
            let mut command = [0; 4];
            if let Ok(Ok(_)) = timeout(Duration::from_secs(2), peer.read_exact(&mut command)).await
            {
                let action = match &command {
                    b"AUTO" => Action::Auto,
                    b"SHOW" => Action::Show,
                    _ => continue,
                };
                dispatch(action);
                let _ = peer.write_all(b"OK").await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn separate_process_relay() {
        const CHILD_DIR: &str = "DSH_RUST_PIPE_FIXTURE_DIR";
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            let second = Instance::acquire(Path::new(&dir)).unwrap();
            assert!(!second.primary);
            second.signal(Action::Auto).await.unwrap();
            second.signal(Action::Show).await.unwrap();
            return;
        }
        let dir = crate::test_support::test_dir();
        let first = Instance::acquire(dir.path()).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(
            first
                .listener()
                .unwrap()
                .listen(move |v| tx.send(v).unwrap()),
        );
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "runtime::single_instance::tests::separate_process_relay",
            ])
            .env(CHILD_DIR, dir.path());
        let status = tokio::task::spawn_blocking(move || child.output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stdout)
        );
        assert_eq!(rx.try_recv().unwrap(), Action::Auto);
        assert_eq!(rx.try_recv().unwrap(), Action::Show);
        server.abort();
        let _ = server.await;
    }
    #[tokio::test]
    async fn second_instance_relay_and_cleanup() {
        let a = crate::test_support::test_dir();
        let b = crate::test_support::test_dir();
        let first = Instance::acquire(a.path()).unwrap();
        let second = Instance::acquire(a.path()).unwrap();
        assert!(first.primary && !second.primary);
        assert!(Instance::acquire(b.path()).unwrap().primary);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(
            first
                .listener()
                .unwrap()
                .listen(move |v| tx.send(v).unwrap()),
        );
        for action in [Action::Auto, Action::Show, Action::Auto] {
            second.signal(action).await.unwrap();
            assert_eq!(rx.recv().await, Some(action));
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        drop(first);
        drop(second);
        assert!(Instance::acquire(a.path()).unwrap().primary);
    }
}
