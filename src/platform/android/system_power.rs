use anyhow::Result;

pub(crate) fn probe() -> Result<()> {
    Ok(())
}

pub(crate) fn execute(action: crate::features::host::power::Action) -> Result<()> {
    match action {
        crate::features::host::power::Action::Reboot => {
            let _ = std::process::Command::new("/system/bin/reboot").spawn();
        }
        crate::features::host::power::Action::Shutdown => {
            let _ = std::process::Command::new("/system/bin/reboot")
                .arg("-p")
                .spawn();
        }
    }
    Ok(())
}

pub(crate) fn lock_session() -> Result<()> {
    let _ = super::agent::send_key_event(26 /* KEYCODE_POWER */, 0, 0);
    let _ = super::agent::send_key_event(26, 1, 0);
    Ok(())
}
