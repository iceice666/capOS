/// Connect all three streams to one PTY. Wait until the intended reader is ready
/// before sending the escape key or approving an export.
pub fn terminal_with(
    cmd: &mut std::process::Command,
    prompt: &str,
    reply: &[u8],
    code: i32,
    mut before_reply: impl FnMut(),
) -> String {
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::ptr::null_mut;
    use std::time::{Duration, Instant};

    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty initializes two owned descriptors on success, with default
    // terminal settings and no output buffer for the device name.
    let (mut master, slave) = unsafe {
        assert_eq!(
            libc::openpty(&mut master, &mut slave, null_mut(), null_mut(), null_mut()),
            0
        );
        (File::from_raw_fd(master), File::from_raw_fd(slave))
    };
    let mut child = cmd
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave.try_clone().unwrap())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut bytes = Vec::new();
    let mut sent = false;
    loop {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("stalled terminal: {}", String::from_utf8_lossy(&bytes));
        }
        let mut fd = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized pollfd borrows the live master descriptor.
        if unsafe { libc::poll(&mut fd, 1, 50) } > 0 {
            let mut buf = [0; 4096];
            let n = master.read(&mut buf).unwrap();
            bytes.extend_from_slice(&buf[..n]);
            if !sent && String::from_utf8_lossy(&bytes).contains(prompt) {
                before_reply();
                master.write_all(reply).unwrap();
                sent = true;
            }
        } else if child.try_wait().unwrap().is_some() {
            break;
        }
    }
    let log = String::from_utf8_lossy(&bytes).into_owned();
    assert!(sent, "{log}");
    assert_eq!(child.wait().unwrap().code(), Some(code), "{log}");
    log
}
