use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    time::Instant,
};

use diesel::connection::{Instrumentation, InstrumentationEvent};

thread_local! {
    static QUERY_PERF_TRACKER: RefCell<HashMap<String, Instant>> = RefCell::new(HashMap::new());
    static HIDES_ESTABLISHING: Cell<bool> = const { Cell::new(false) };
}

/// Diesel asks for the logger of a connection while it establishes it, on the same thread. That of a connection which
/// `establish` opens logs neither the URL nor what the driver says about it, as both can have the credentials.
pub fn hide_establishing<T>(establish: impl FnOnce() -> T) -> T {
    struct Restore(bool);

    impl Drop for Restore {
        fn drop(&mut self) {
            HIDES_ESTABLISHING.set(self.0);
        }
    }

    let _restore = Restore(HIDES_ESTABLISHING.replace(true));
    establish()
}

pub fn simple_logger() -> Option<Box<dyn Instrumentation>> {
    let hides_establishing = HIDES_ESTABLISHING.get();
    Some(Box::new(move |event: InstrumentationEvent<'_>| match event {
        InstrumentationEvent::StartEstablishConnection {
            ..
        } if hides_establishing => debug!("Establishing connection"),
        InstrumentationEvent::FinishEstablishConnection {
            error,
            ..
        } if hides_establishing => {
            if error.is_some() {
                error!("Error during establishing a connection");
            } else {
                debug!("Connection established");
            }
        }
        InstrumentationEvent::StartEstablishConnection {
            url,
            ..
        } => {
            debug!("Establishing connection: {url}");
        }
        InstrumentationEvent::FinishEstablishConnection {
            url,
            error,
            ..
        } => {
            if let Some(e) = error {
                error!("Error during establishing a connection with {url}: {e:?}");
            } else {
                debug!("Connection established: {url}");
            }
        }
        InstrumentationEvent::StartQuery {
            query,
            ..
        } => {
            let query_string = format!("{query:?}");
            let start = Instant::now();
            QUERY_PERF_TRACKER.with_borrow_mut(|map| {
                map.insert(query_string, start);
            });
        }
        InstrumentationEvent::FinishQuery {
            query,
            ..
        } => {
            let query_string = format!("{query:?}");
            QUERY_PERF_TRACKER.with_borrow_mut(|map| {
                if let Some(start) = map.remove(&query_string) {
                    let duration = start.elapsed();
                    if duration.as_secs() >= 5 {
                        warn!("SLOW QUERY [{:.2}s]: {}", duration.as_secs_f32(), query_string);
                    } else if duration.as_secs() >= 1 {
                        info!("SLOW QUERY [{:.2}s]: {}", duration.as_secs_f32(), query_string);
                    } else {
                        debug!("QUERY [{duration:?}]: {query_string}");
                    }
                }
            });
        }
        _ => {}
    }))
}
