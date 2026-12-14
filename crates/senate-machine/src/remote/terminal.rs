//! Only the terminal input frames deliberately supported by remote attach
//! can cross to its PTY. A watch can acknowledge a painted screen.

use std::time::Duration;

use anyhow::{Context, bail, ensure};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, split};
use tokio::sync::watch;
use tokio::time::timeout;

use crate::host::{COLORS, FOCUS, IO_CHUNK, KEYS, RESIZE};

const IDLE: Duration = Duration::from_secs(30 * 60);
const IO_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) async fn relay(
    wire: impl AsyncRead + AsyncWrite + Unpin,
    mut host: crate::local::Stream,
    attach: bool,
    report_views: bool,
) -> anyhow::Result<()> {
    let (mut incoming, mut outgoing) = split(wire);
    let (activity, mut events) = watch::channel(());
    let idle = async {
        while let Ok(Ok(())) = timeout(IDLE, events.changed()).await {}
        bail!("remote terminal idle timeout")
    };
    if attach {
        let (mut display, mut input) = host.split();
        tokio::select! {
            result = attach_input(&mut incoming, &mut input, &activity) => result,
            result = output(&mut display, &mut outgoing, &activity) => result,
            result = idle => result,
        }
    } else if report_views {
        let (mut display, mut control) = host.split();
        // This is the read-only host socket. Only the fixed acknowledgement
        // can reach it; remote key, resize and fit bytes close the stream.
        let reads = async {
            while incoming.read_u8().await.ok() == Some(crate::host::watch::VIEWED) {
                send(&mut control, &[crate::host::watch::VIEWED]).await?;
            }
            Ok(())
        };
        tokio::select! {
            result = reads => result,
            result = output(&mut display,&mut outgoing,&activity) => result,
            result = idle => result,
        }
    } else {
        tokio::select! {
            _ = incoming.read_u8() => Ok(()),
            result = output(&mut host, &mut outgoing, &activity) => result,
            result = idle => result,
        }
    }
}

async fn send(to: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> anyhow::Result<()> {
    timeout(IO_TIMEOUT, async {
        to.write_all(bytes).await?;
        to.flush().await
    })
    .await
    .context("remote terminal write stalled")??;
    Ok(())
}

async fn output(
    from: &mut (impl AsyncRead + Unpin),
    to: &mut (impl AsyncWrite + Unpin),
    activity: &watch::Sender<()>,
) -> anyhow::Result<()> {
    let mut bytes = [0; IO_CHUNK];
    loop {
        let len = from.read(&mut bytes).await?;
        if len == 0 {
            return Ok(());
        }
        send(to, &bytes[..len]).await?;
        activity.send_replace(());
    }
}

async fn attach_input(
    from: &mut (impl AsyncRead + Unpin),
    to: &mut (impl AsyncWrite + Unpin),
    activity: &watch::Sender<()>,
) -> anyhow::Result<()> {
    let mut frame = [0; IO_CHUNK + 3];
    loop {
        if from.read(&mut frame[..1]).await? == 0 {
            return Ok(());
        }
        let len = timeout(IO_TIMEOUT, async {
            match frame[0] {
                RESIZE => {
                    from.read_exact(&mut frame[1..5]).await?;
                    Ok(5)
                }
                FOCUS => {
                    from.read_exact(&mut frame[1..2]).await?;
                    Ok(2)
                }
                KEYS | COLORS => {
                    let length = from.read_u16().await?;
                    let n = usize::from(length);
                    ensure!(n <= IO_CHUNK, "oversized terminal input");
                    frame[1..3].copy_from_slice(&length.to_be_bytes());
                    from.read_exact(&mut frame[3..3 + n]).await?;
                    Ok(3 + n)
                }
                _ => bail!("unknown remote terminal input"),
            }
        })
        .await
        .context("incomplete remote terminal input")??;
        send(to, &frame[..len]).await?;
        activity.send_replace(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_watch_receipts_only_acknowledge_the_painted_screen() -> anyhow::Result<()> {
        let (wire, mut client) = tokio::io::duplex(32);
        let (host, mut screen) = crate::local::Stream::pair()?;
        let relay = tokio::spawn(relay(wire, host, false, true));
        client
            .write_all(&[crate::host::watch::VIEWED, RESIZE])
            .await?;
        let mut received = Vec::new();
        screen.read_to_end(&mut received).await?;
        relay.await??;
        assert_eq!(received, [crate::host::watch::VIEWED]);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_terminal_writes_time_out() -> anyhow::Result<()> {
        let (mut writer, _reader) = tokio::io::duplex(1);
        let start = tokio::time::Instant::now();
        assert!(send(&mut writer, b"two").await.is_err());
        assert!(start.elapsed() >= IO_TIMEOUT);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn an_idle_terminal_stream_closes() -> anyhow::Result<()> {
        let (wire, _peer) = tokio::io::duplex(1);
        let (host, _remote_host) = crate::local::Stream::pair()?;
        let start = tokio::time::Instant::now();
        assert!(relay(wire, host, false, false).await.is_err());
        assert!(start.elapsed() >= IDLE);
        Ok(())
    }

    #[tokio::test]
    async fn attach_forwards_only_complete_known_frames() -> anyhow::Result<()> {
        let input = [
            RESIZE, 0, 24, 0, 80, FOCUS, 1, FOCUS, 0, KEYS, 0, 2, b'a', b'b', 99,
        ];
        let mut from = input.as_slice();
        let mut host = Vec::new();
        assert!(
            attach_input(&mut from, &mut host, &watch::channel(()).0)
                .await
                .is_err()
        );
        assert_eq!(host, &input[..input.len() - 1]);
        let mut from = [KEYS, 0, 2, b'a'].as_slice();
        assert!(
            attach_input(&mut from, &mut host, &watch::channel(()).0)
                .await
                .is_err()
        );
        assert_eq!(host, &input[..input.len() - 1]);
        let mut from = [FOCUS].as_slice();
        assert!(
            attach_input(&mut from, &mut host, &watch::channel(()).0)
                .await
                .is_err()
        );
        assert_eq!(host, &input[..input.len() - 1]);
        Ok(())
    }
}
