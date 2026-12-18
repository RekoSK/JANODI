use std::rc::Rc;
use std::time::Duration;

use gtk::{gdk_pixbuf::Pixbuf, glib};

use crate::App;
use crate::body::RichBody;
use crate::bus::named_icon;
use crate::inbox::{Action, Message, Urgency};

pub fn start(app: &Rc<App>) {
    // Load oldest first so the progress example opens at the front of the stack.
    let icon = named_icon("folder");
    let batch = samples()
        .into_iter()
        .map(|mut sample| {
            sample.icon = named_icon(&sample.app_icon);
            sample
        })
        .chain(std::iter::once(progress_sample(24, icon.clone())));
    let id = app.receive_batch(batch);
    let weak = Rc::downgrade(app);
    let mut updates = [38, 51, 65, 78, 91, 100, 100, 10, 24].into_iter().cycle();
    glib::timeout_add_local(Duration::from_millis(900), move || {
        let Some(app) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        let selected = app
            .inbox
            .borrow()
            .progress_notice(id)
            .map(|notice| notice.message.progress);
        match selected {
            Some(percent) => {
                let next = updates.next().unwrap();
                if percent != Some(next) {
                    app.receive(id, progress_sample(next, icon.clone()));
                }
            }
            None => return glib::ControlFlow::Break,
        }
        glib::ControlFlow::Continue
    });
}

fn samples() -> [Message; 7] {
    [
        Message {
            urgency: Urgency::Critical,
            critical: true,
            ..sample(
                "Power",
                "Battery critically low",
                "Plug in your charger to keep working.",
                "dialog-warning",
            )
        },
        sample("Calendar", "", "Design review starts in 10 minutes.", ""),
        Message {
            actions: vec![
                action("report", "Open backup report"),
                action("destination", "Show destination folder"),
                action("settings", "Manage backup settings"),
            ],
            ..sample(
                "Files",
                "Backup report",
                concat!(
                    "Backup completed at 09:41.\n\n",
                    "Copied 142 documents.\n",
                    "Copied 78 photos.\n",
                    "Copied 20 music files.\n\n",
                    "All files passed verification. The drive can be safely ejected.",
                ),
                "drive-harddisk",
            )
        },
        sample(
            "Messages",
            "Alex",
            "I finished editing the photos from our trip.",
            "image-x-generic",
        ),
        Message {
            actions: vec![action("open", "Open photos"), action("done", "Mark read")],
            ..sample(
                "Messages",
                "Alex",
                "There are three ready to view.",
                "image-x-generic",
            )
        },
        Message {
            urgency: Urgency::Low,
            transient: true,
            ..sample("Network", "Wi-Fi connected", "", "network-wireless")
        },
        rich_sample(),
    ]
}

fn rich_sample() -> Message {
    let markup = concat!(
        "<b>240 files</b> <i>verified</i> · <u>Local backup</u>\n",
        "<a href=\"https://specifications.freedesktop.org/notification/latest/markup.html\">",
        "Notification formatting guide</a>",
    );
    let (body, rich_body) = RichBody::parse(markup.to_owned());
    Message {
        body,
        rich_body: rich_body.map(Rc::new),
        ..sample("Files", "Backup summary", "", "drive-harddisk")
    }
}

fn progress_sample(percent: u8, icon: Option<Pixbuf>) -> Message {
    Message {
        progress: Some(percent),
        synchronous: true,
        icon,
        ..sample(
            "Files",
            "Copying files",
            "Scroll to browse the samples, or use the arrows.",
            "folder",
        )
    }
}

fn sample(app: &str, summary: &str, body: &str, icon: &str) -> Message {
    Message {
        app: app.into(),
        summary: summary.into(),
        body: body.into(),
        app_icon: icon.into(),
        ..Message::default()
    }
}

fn action(key: &str, label: &str) -> Action {
    Action {
        key: key.into(),
        label: label.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::body::Part;

    #[test]
    fn rich_sample_exercises_formatting_and_links_without_embedded_images() {
        let message = rich_sample();
        let rich = message
            .rich_body
            .expect("rich demo sample should parse markup");

        assert!(
            !rich
                .parts
                .iter()
                .any(|part| matches!(part, Part::Image { .. })),
            "demo sample should not embed a preview image"
        );
        assert!(
            !message.body.contains("Backup breakdown"),
            "demo sample should not retain image-specific alt text"
        );
        assert!(rich.parts.iter().any(|part| matches!(
            part,
            Part::Text(text, style) if text == "240 files" && style.emphasis.bold
        )));
        assert!(rich.parts.iter().any(|part| matches!(
            part,
            Part::Text(text, style) if text == "verified" && style.emphasis.italic
        )));
        assert!(rich.parts.iter().any(|part| matches!(
            part,
            Part::Text(text, style) if text == "Local backup" && style.emphasis.underline
        )));
        assert_eq!(rich.links.len(), 1);
        assert_eq!(
            rich.links[0].uri,
            "https://specifications.freedesktop.org/notification/latest/markup.html"
        );
        assert_eq!(rich.links[0].label, "Notification formatting guide");
    }
}
