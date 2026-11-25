use std::sync::{Arc, Mutex, OnceLock, Weak};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserChange {
    Runtime,
    Tabs,
    Titles,
    Input,
    Overlay,
    Screencast,
}

pub type ChangeListener = dyn Fn(BrowserChange) + Send + Sync;

fn listeners() -> &'static Mutex<Vec<Weak<ChangeListener>>> {
    static LISTENERS: OnceLock<Mutex<Vec<Weak<ChangeListener>>>> = OnceLock::new();
    LISTENERS.get_or_init(Default::default)
}

pub fn listen(listener: &Arc<ChangeListener>) {
    let mut listeners = listeners()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    listeners.retain(|known| known.strong_count() > 0);
    listeners.push(Arc::downgrade(listener));
}

pub fn notify(change: BrowserChange) {
    let live = listeners()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .filter_map(Weak::upgrade)
        .collect::<Vec<_>>();
    for listener in live {
        listener(change);
    }
}

pub fn watch_targets(browser: &headless_chrome::Browser) {
    browser.add_target_listener(Arc::new(|_| notify(BrowserChange::Tabs)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn listeners_hear_changes_only_while_alive() {
        let heard = Arc::new(AtomicUsize::new(0));
        let listener: Arc<ChangeListener> = {
            let heard = heard.clone();
            Arc::new(move |change| {
                if change == BrowserChange::Overlay {
                    heard.fetch_add(1, Ordering::SeqCst);
                }
            })
        };
        listen(&listener);
        notify(BrowserChange::Overlay);
        notify(BrowserChange::Tabs);
        assert_eq!(heard.load(Ordering::SeqCst), 1);
        drop(listener);
        notify(BrowserChange::Overlay);
        assert_eq!(heard.load(Ordering::SeqCst), 1);
    }
}
