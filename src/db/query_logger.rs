use std::{cell::RefCell, collections::HashMap, time::Instant};

use diesel::connection::{Instrumentation, InstrumentationEvent};

thread_local! {
    static QUERY_PERF_TRACKER: RefCell<HashMap<String, Instant>> = RefCell::new(HashMap::new());
}

pub fn simple_logger() -> Option<Box<dyn Instrumentation>> {
    Some(Box::new(|event: InstrumentationEvent<'_>| match event {
        // Don't log the URL of a connection, it contains the database password
        InstrumentationEvent::StartEstablishConnection {
            ..
        } => {
            debug!("Establishing connection");
        }
        InstrumentationEvent::FinishEstablishConnection {
            error,
            ..
        } => {
            if let Some(e) = error {
                error!("Error during establishing a connection: {e:?}");
            } else {
                debug!("Connection established");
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
