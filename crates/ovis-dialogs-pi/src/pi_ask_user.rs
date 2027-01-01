use crate::core_compat::shared::{
    DialogReader, DialogReaderOptions, ListMode, RereadMode, dialog_reader,
};

/// `@eko24ive/pi-ask`'s `ask_user` form is read from the web UI's pi extension and answered through
/// `pi-ask`'s own submit event (`server/pi-ask-bridge.ts`), never from the screen.
pub fn readers() -> Vec<DialogReader> {
    vec![dialog_reader(
        "pi-ask-user",
        &["pi"],
        85,
        |_screen, _ctx| None,
        DialogReaderOptions {
            reread: Some(RereadMode::BeforeCommit),
            list: Some(ListMode::None),
            ..DialogReaderOptions::default()
        },
    )]
}
