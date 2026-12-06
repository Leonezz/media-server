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
// Facet 2: Structured signaling & protocol events (`target = "yams.event"`)
// ============================================================================

#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! obs_event {
    (info, $($fields:tt)+) => {
        $crate::__private::tracing::event!(
            target: $crate::EVENT_TARGET,
            $crate::__private::tracing::Level::INFO,
            $($fields)+
        )
    };
    (warn, $($fields:tt)+) => {
        $crate::__private::tracing::event!(
            target: $crate::EVENT_TARGET,
            $crate::__private::tracing::Level::WARN,
            $($fields)+
        )
    };
    (error, $($fields:tt)+) => {
        $crate::__private::tracing::event!(
            target: $crate::EVENT_TARGET,
            $crate::__private::tracing::Level::ERROR,
            $($fields)+
        )
    };
}

#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! obs_event {
    (info, $($fields:tt)+) => {
        if false {
            $crate::__private::tracing::event!(
                target: $crate::EVENT_TARGET,
                $crate::__private::tracing::Level::INFO,
                $($fields)+
            );
        }
    };
    (warn, $($fields:tt)+) => {
        if false {
            $crate::__private::tracing::event!(
                target: $crate::EVENT_TARGET,
                $crate::__private::tracing::Level::WARN,
                $($fields)+
            );
        }
    };
    (error, $($fields:tt)+) => {
        if false {
            $crate::__private::tracing::event!(
                target: $crate::EVENT_TARGET,
                $crate::__private::tracing::Level::ERROR,
                $($fields)+
            );
        }
    };
}
