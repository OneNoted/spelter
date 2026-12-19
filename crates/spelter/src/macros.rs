/// Say which resource types a provider manages.
///
/// ```ignore
/// spelter::manages!(Files: File, Directory);
/// ```
#[cfg(not(spelter_function))]
#[macro_export]
macro_rules! manages {
    ($provider:ty: $($resource:ty),+ $(,)?) => {
        $(
            $crate::__inventory::submit! {
                $crate::Registration {
                    kind: <$resource as $crate::Resource>::TYPE,
                    origin: <$resource as $crate::Resource>::ORIGIN,
                    ensure: $crate::Registry::ensure::<$resource>,
                }
            }
        )+
        impl $crate::Manages for $provider {
            type Kinds = $crate::__kinds!($($resource),+);

            fn register(&self, registry: &mut $crate::Registry) {
                $(registry.add::<$resource>(::core::clone::Clone::clone(self));)+
            }
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __kinds {
    () => { () };
    ($head:ty $(, $rest:ty)*) => { ($head, $crate::__kinds!($($rest),*)) };
}

#[cfg(spelter_function)]
#[macro_export]
macro_rules! manages {
    ($provider:ty: $($resource:ty),+ $(,)?) => {};
}

#[cfg(not(spelter_function))]
#[doc(hidden)]
#[macro_export]
macro_rules! __listed {
    ($resource:ty) => {
        const _: () = $crate::listed::<$resource, _>();
    };
}

#[cfg(spelter_function)]
#[doc(hidden)]
#[macro_export]
macro_rules! __listed {
    ($resource:ty) => {};
}
