use futures_util::StreamExt;
use std::{
    sync::mpsc,
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::sync::oneshot;
use twodrive_fs::DirectoryRequests;
use zbus::{Connection, Proxy, zvariant::OwnedFd};

pub(super) struct Monitor {
    worker: Option<(oneshot::Sender<()>, JoinHandle<()>)>,
}

impl Monitor {
    pub(super) fn start(requests: DirectoryRequests) -> Self {
        let (stop, mut stopped) = oneshot::channel();
        let (ready, started) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async {
                loop {
                    tokio::select! {
                        _ = &mut stopped => break,
                        _ = watch_logind(&requests, &ready) => {}
                    }
                    requests.resume();
                    // No logind is also a valid environment for a FUSE mount.
                    let _ = ready.try_send(());
                    tokio::select! {
                        _ = &mut stopped => break,
                        _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                    }
                }
                requests.resume();
            });
        });
        // Wait for the signal subscription before serving cold requests on
        // logind systems. Unavailable D-Bus must not prevent a mount.
        let _ = started.recv_timeout(Duration::from_secs(2));
        Self {
            worker: Some((stop, worker)),
        }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        let (stop, worker) = self.worker.take().unwrap();
        let _ = stop.send(());
        // The receiver cancels even a D-Bus call that has not returned.
        let _ = worker.join();
    }
}

async fn watch_logind(
    requests: &DirectoryRequests,
    ready: &mpsc::SyncSender<()>,
) -> anyhow::Result<()> {
    let connection = Connection::system().await?;
    let manager = Proxy::new(
        &connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await?;
    let mut signals = manager.receive_signal("PrepareForSleep").await?;
    let mut inhibitor = Some(inhibit(&manager).await?);
    let _ = ready.try_send(());
    while let Some(signal) = signals.next().await {
        let preparing = signal.body().deserialize::<bool>()?;
        if preparing {
            let count = requests.prepare_for_sleep();
            eprintln!("mount-lifecycle sleep-prepared directory-replies={count}");
            inhibitor.take();
        } else {
            inhibitor = Some(inhibit(&manager).await?);
            requests.resume();
            eprintln!("mount-lifecycle sleep-resumed");
        }
    }
    Ok(())
}

async fn inhibit(manager: &Proxy<'_>) -> zbus::Result<OwnedFd> {
    manager
        .call(
            "Inhibit",
            &(
                "sleep",
                "TwoDrive",
                "Release pending cloud directory requests before sleep",
                "delay",
            ),
        )
        .await
}
