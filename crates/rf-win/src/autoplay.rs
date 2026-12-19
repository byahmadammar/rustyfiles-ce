//! What Windows' AutoPlay setting asks for when a removable drive comes, read for the times no Explorer is there to do it (issue 1285:
//! "AutoPlay" did nothing with rustyfiles as the Windows shell). Explorer shows the AutoPlay prompt and runs the chosen handler; its
//! prompt is a notification of the shell that does not come without it. So the user's own choice is read and followed where it can
//! be: nothing when AutoPlay is off or "Take no action" is chosen, otherwise the drive is opened (the choice most AutoPlay prompts
//! end with; a third-party handler cannot be started faithfully from here).

/// What to do for a removable drive that has just come.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrival {
    /// AutoPlay is off, or "Take no action" is chosen for removable drives.
    Nothing,
    /// Open the drive in a file window.
    OpenDrive,
}

/// The decision, on what the registry says: `disabled` is `DisableAutoplay` (1: off), `choice` the handler chosen for removable
/// drives (`UserChosenExecuteHandlers\StorageOnArrival`; none when "Ask me every time").
pub fn decide(disabled: Option<u32>, choice: Option<&str>) -> Arrival {
    if disabled == Some(1) {
        return Arrival::Nothing;
    }
    match choice {
        Some(c) if c.eq_ignore_ascii_case("MSTakeNoAction") => Arrival::Nothing,
        _ => Arrival::OpenDrive,
    }
}

/// Reads the user's AutoPlay setting and decides.
pub fn on_removable_arrival() -> Arrival {
    const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\AutoplayHandlers";
    let disabled = windows_registry::CURRENT_USER
        .open(KEY)
        .ok()
        .and_then(|k| k.get_u32("DisableAutoplay").ok());
    let choice = windows_registry::CURRENT_USER
        .open(format!(r"{KEY}\UserChosenExecuteHandlers"))
        .ok()
        .and_then(|k| k.get_string("StorageOnArrival").ok());
    decide(disabled, choice.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_users_autoplay_choice_is_followed() {
        assert_eq!(decide(Some(1), None), Arrival::Nothing, "AutoPlay off");
        assert_eq!(
            decide(Some(1), Some("MSOpenFolder")),
            Arrival::Nothing,
            "off wins over a choice"
        );
        assert_eq!(decide(Some(0), Some("MSTakeNoAction")), Arrival::Nothing);
        assert_eq!(decide(Some(0), Some("mstakenoaction")), Arrival::Nothing);
        assert_eq!(decide(Some(0), Some("MSOpenFolder")), Arrival::OpenDrive);
        assert_eq!(
            decide(None, None),
            Arrival::OpenDrive,
            "ask every time: the drive is opened"
        );
        assert_eq!(
            decide(Some(0), Some("SomeVendorImport")),
            Arrival::OpenDrive
        );
    }
}
