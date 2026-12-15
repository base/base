//! Check the offline bootnode command's machine-readable output and diagnostics.

use std::process::Command;

#[test]
fn offline_enr_warns_only_for_missing_ips_and_keeps_stdout_clean() {
    for (ip, should_warn) in
        [("0.0.0.0", true), ("::", true), ("192.0.2.1", false), ("2001:db8::1", false)]
    {
        let output = Command::new(env!("CARGO_BIN_EXE_base-consensus"))
            .args(["bootnode-enr", "--p2p.priv.raw", &"01".repeat(32), "--p2p.listen.ip", ip])
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{ip}: {stderr}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.starts_with("enr:") && stdout.lines().count() == 1, "{ip}: {stdout}");
        if should_warn {
            assert!(
                stderr.contains("startup snapshot") && stderr.contains("--p2p.advertise.ip"),
                "{ip}: {stderr}"
            );
        } else {
            assert!(stderr.is_empty(), "{ip}: {stderr}");
        }
    }
}
