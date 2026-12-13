// ============================================================================
// Facet 1: Low-cardinality TSDB metrics (Prometheus / OTLP)
// ============================================================================

#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! counter {
    ($($tt:tt)*) => {
        $crate::__private::metrics::counter!($($tt)*)
    };
}

#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! counter {
    ($name:expr $(, $k:expr => $v:expr)* $(,)?) => {{
        if false {
            let _ = &$name;
            $( let _ = (&$k, &$v); )*
        }
        $crate::__private::NoopCounter
    }};
}

#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! gauge {
    ($($tt:tt)*) => {
        $crate::__private::metrics::gauge!($($tt)*)
    };
}

#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! gauge {
    ($name:expr $(, $k:expr => $v:expr)* $(,)?) => {{
        if false {
            let _ = &$name;
            $( let _ = (&$k, &$v); )*
        }
        $crate::__private::NoopGauge
    }};
}

#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! histogram {
    ($($tt:tt)*) => {
        $crate::__private::metrics::histogram!($($tt)*)
    };
}

#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! histogram {
    ($name:expr $(, $k:expr => $v:expr)* $(,)?) => {{
        if false {
            let _ = &$name;
            $( let _ = (&$k, &$v); )*
        }
        $crate::__private::NoopHistogram
    }};
}

// ============================================================================
// Facet 2: submit explicit domain facts directly to their owning application.
#[macro_export]
macro_rules! obs_event {
    ($sink:expr, $level:ident, $domain:literal, $kind:literal $(, $name:ident = $value:expr)* $(,)?) => {{
        let sink = &$sink;
        if sink.enabled() {
            sink.emit($crate::EventLevel::$level,$domain,$kind,
                $crate::__private::serde_json::json!({$((stringify!($name)): $value),*}));
        }
    }};
}

/// Register terminal fields when a resource becomes externally visible.
/// The guard owns final delivery even if its task is aborted.
#[macro_export]
macro_rules! obs_on_close {
    ($guard:expr, $domain:literal, $kind:literal $(, $name:ident = $value:expr)* $(,)?) => {{
        let guard = &$guard;
        if guard.events().enabled() {
            guard.on_close($domain,$kind,
                $crate::__private::serde_json::json!({$((stringify!($name)): $value),*}));
        }
    }};
}
