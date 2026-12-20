//! The large preview, drawn by macOS, which knows far more kinds of files than
//! this app does.

use std::{cell::Cell, path::PathBuf};

use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained,
    runtime::ProtocolObject,
};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSBackingStoreType, NSColor, NSFloatingWindowLevel, NSPanel,
    NSTextAlignment, NSTextField, NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString, NSURL};
use objc2_quick_look_ui::{QLPreviewItem, QLPreviewView, QLPreviewViewStyle};
use recovery_core::{CancelToken, Control, FileSource, FoundFile, recover};

use crate::{memory_disk::MemoryDisk, work::describe};

/// It has to fit in memory.
const MAX_SIZE: u64 = 2 << 30;
const SIZE: NSSize = NSSize::new(900., 640.);

/// A copy of a found file, in memory.
pub struct Copy {
    path: PathBuf,
    _disk: MemoryDisk,
}

/// Reads the source, so call this in the background. Fails with a reason to
/// show.
pub fn copy(source: &FileSource, file: &FoundFile, cancel: &CancelToken) -> Result<Copy, String> {
    if file.size > MAX_SIZE {
        return Err("Too large to preview. Recover it to see it.".into());
    }
    let disk = MemoryDisk::new(file.size).map_err(|e| describe(&e))?;
    let mut control = Control {
        cancel: cancel.clone(),
        on_progress: &mut |_| {},
    };
    let report = recover(
        source,
        std::slice::from_ref(file),
        disk.folder(),
        &mut control,
    )
    .map_err(|e| describe(&e))?;
    if let Some(saved) = report.files.into_iter().next() {
        return Ok(Copy {
            path: saved.path,
            _disk: disk,
        });
    }
    let failed = report.failed.into_iter().next().map(|f| f.error);
    let error = report.stopped.or(failed);
    Err(error.map_or("Cannot be read".into(), |e| describe(&e)))
}

define_class!(
    /// Leaves the keyboard to the main window, so that the arrow keys keep
    /// choosing files there.
    // SAFETY: NSPanel may be subclassed, and this has no Drop.
    #[unsafe(super(NSPanel))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Cell<bool>]
    struct Panel;

    impl Panel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            false
        }

        #[unsafe(method(close))]
        fn note_close(&self) {
            self.ivars().set(true);
            // SAFETY: the superclass has this method.
            unsafe { msg_send![super(self), close] }
        }
    }
);

/// An open preview window. Dropping it closes the window.
pub struct QuickLook {
    panel: Retained<Panel>,
    view: Retained<QLPreviewView>,
    label: Retained<NSTextField>,
    /// What is shown now.
    copy: Option<Copy>,
}

impl QuickLook {
    /// `None` if macOS cannot make one.
    pub fn open() -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let frame = NSRect::new(NSPoint::ZERO, SIZE);
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Resizable
            | NSWindowStyleMask::NonactivatingPanel;
        let panel = Panel::alloc(mtm).set_ivars(Cell::new(false));
        // SAFETY: this is NSWindow's designated initializer.
        let panel: Retained<Panel> = unsafe {
            msg_send![
                super(panel),
                initWithContentRect: frame,
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: false,
            ]
        };
        // SAFETY: we own the panel, so closing it must not release it.
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setLevel(NSFloatingWindowLevel);
        panel.setMinSize(NSSize::new(320., 240.));

        // SAFETY: called on the main thread, with a valid frame.
        let view = unsafe {
            QLPreviewView::initWithFrame_style(
                QLPreviewView::alloc(mtm),
                frame,
                QLPreviewViewStyle::Normal,
            )
        }?;
        // SAFETY: the view is open.
        unsafe { view.setAutostarts(true) };
        view.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );

        let label = NSTextField::wrappingLabelWithString(&NSString::new(), mtm);
        label.setAlignment(NSTextAlignment::Center);
        label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        label.setFrame(NSRect::new(
            NSPoint::new(20., SIZE.height / 2. - 30.),
            NSSize::new(SIZE.width - 40., 60.),
        ));
        label.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewMinYMargin
                | NSAutoresizingMaskOptions::ViewMaxYMargin,
        );

        let content = panel.contentView()?;
        content.addSubview(&view);
        content.addSubview(&label);
        panel.center();
        panel.orderFront(None);
        Some(Self {
            panel,
            view,
            label,
            copy: None,
        })
    }

    /// The user closed the window.
    pub fn is_closed(&self) -> bool {
        self.panel.ivars().get()
    }

    pub fn show_loading(&mut self, name: &str) {
        self.panel.setTitle(&NSString::from_str(name));
        self.show_text("Loading…");
    }

    pub fn show(&mut self, loaded: Result<Copy, String>) {
        let copy = match loaded {
            Ok(copy) => copy,
            Err(reason) => return self.show_text(&reason),
        };
        if let Some(url) = NSURL::from_file_path(&copy.path) {
            self.set_item(Some(ProtocolObject::from_ref(&*url)));
            self.label.setHidden(true);
            self.view.setHidden(false);
            self.copy = Some(copy);
        }
    }

    fn show_text(&mut self, text: &str) {
        self.set_item(None);
        self.copy = None;
        self.label.setStringValue(&NSString::from_str(text));
        self.label.setHidden(false);
        self.view.setHidden(true);
    }

    fn set_item(&self, item: Option<&ProtocolObject<dyn QLPreviewItem>>) {
        // A closed view cannot show anything any more.
        if !self.is_closed() {
            // SAFETY: the view is open, and keeps the item.
            unsafe { self.view.setPreviewItem(item) };
        }
    }
}

impl Drop for QuickLook {
    fn drop(&mut self) {
        // Also closes the view, before the copy goes.
        if !self.is_closed() {
            self.panel.close();
        }
    }
}

#[cfg(test)]
mod tests {
    // GPUI has a `test` of its own.
    use std::{path::Path, prelude::v1::test};

    use recovery_core::Confidence;

    use super::*;

    #[test]
    fn copies_a_file_whose_image_is_on_the_startup_drive() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../recovery-core/tests/fixtures/anim.gif");
        let source = FileSource::open(&path).unwrap();
        let contents = std::fs::read(&path).unwrap();
        let mut file = FoundFile {
            offset: 0,
            size: contents.len() as u64,
            extension: "gif".into(),
            confidence: Confidence::High,
            path: Some("Trip/anim.gif".into()),
            created: None,
            modified: None,
            extents: vec![],
            inline: None,
        };
        let cancel = CancelToken::default();
        let copied = copy(&source, &file, &cancel).unwrap();
        assert!(copied.path.ends_with("Trip/anim.gif"));
        assert_eq!(std::fs::read(&copied.path).unwrap(), contents);

        file.size = MAX_SIZE + 1;
        assert!(copy(&source, &file, &cancel).is_err());
        file.size = 1;
        cancel.cancel();
        assert!(copy(&source, &file, &cancel).is_err());
    }
}
