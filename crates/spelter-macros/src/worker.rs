//! A field drives all three representations, the native value, Wasm decoder
//! and typed contract. Service targets are only linked into the native build.

use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{DeriveInput, Error, Field, Fields, Ident, LitStr, Result, Type};

enum Role {
    Field,
    Flatten,
    Service(Box<Type>),
    Consumer,
}

fn attributes(field: &Field, entry: bool) -> Result<(Option<String>, Role)> {
    let mut name = None;
    let mut role = Role::Field;
    for attr in field.attrs.iter().filter(|a| a.path().is_ident("binding")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                if name.is_some() || matches!(role, Role::Flatten) {
                    return Err(meta.error("expected a single name on a direct binding"));
                }
                name = Some(meta.value()?.parse::<LitStr>()?.value());
                return Ok(());
            }
            if !matches!(role, Role::Field) {
                return Err(meta.error("choose only one of flatten, service or consumer"));
            }
            role = if meta.path.is_ident("flatten") && name.is_none() {
                Role::Flatten
            } else if entry && meta.path.is_ident("service") {
                Role::Service(meta.value()?.parse()?)
            } else if entry && meta.path.is_ident("consumer") {
                Role::Consumer
            } else if !entry {
                return Err(meta.error(
                    "expected name or flatten. Declare services and consumers on the Worker",
                ));
            } else {
                return Err(meta.error("expected name, flatten, service or consumer"));
            };
            Ok(())
        })?;
    }
    Ok((name, role))
}

fn entrypoint(name: &Ident, services: &[TokenStream2], consumer: Option<&Type>) -> TokenStream2 {
    let queue = consumer.map(|ty| quote! {
        #[cfg(target_arch = "wasm32")]
        #[::worker::event(queue)]
        async fn __spelter_queue(
            batch: ::worker::MessageBatch<<#ty as ::spelter_worker::QueueBinding>::Message>,
            env: ::worker::Env,
            ctx: ::worker::Context,
        ) -> ::worker::Result<()> {
            let handler = <#name as ::spelter_worker::WorkerBindings>::from_env(&env)?;
            <#name as ::spelter_worker::Consume<<#ty as ::spelter_worker::QueueBinding>::Message>>::consume(
                &handler, batch, ctx
            ).await
        }
    });
    quote! {
        #queue
        impl ::spelter_worker::Worker for #name {
            const CONTRACT: &'static str = ::spelter_worker::const_str::concat!(
                module_path!(), "::", stringify!(#name), "\n",
                <#name as ::spelter_worker::WorkerBindings>::FIELDS
            );
            #[cfg(not(target_arch = "wasm32"))]
            const SOURCE: ::spelter_worker::Source = ::spelter_worker::Source {
                name: stringify!(#name),
                directory: env!("CARGO_MANIFEST_DIR"),
                contract: <Self as ::spelter_worker::Worker>::CONTRACT,
                services: &[#(#services),*],
            };
        }

        #[cfg(target_arch = "wasm32")]
        const _: () = {
            const CONTRACT: &str = <#name as ::spelter_worker::Worker>::CONTRACT;
            #[used]
            #[unsafe(link_section = "spelter.worker.v1")]
            static DESCRIPTOR: [u8; CONTRACT.len()] =
                ::spelter_worker::const_str::to_byte_array!(CONTRACT);
        };

        #[cfg(target_arch = "wasm32")]
        #[::worker::event(fetch)]
        async fn __spelter_fetch(
            request: ::worker::Request,
            env: ::worker::Env,
            ctx: ::worker::Context,
        ) -> ::worker::Result<::worker::Response> {
            let handler = <#name as ::spelter_worker::WorkerBindings>::from_env(&env)?;
            <#name as ::spelter_worker::Fetch>::fetch(&handler, request, ctx).await
        }
    }
}

pub(super) fn derive(input: &DeriveInput, entry: bool) -> Result<TokenStream2> {
    if !input.generics.params.is_empty() {
        return Err(Error::new_spanned(
            &input.generics,
            "a Worker binding contract needs concrete field types",
        ));
    }
    let name = &input.ident;
    let syn::Data::Struct(syn::DataStruct {
        fields: Fields::Named(fields),
        ..
    }) = &input.data
    else {
        return Err(Error::new(
            name.span(),
            "WorkerBindings requires a struct with named fields",
        ));
    };
    let mut services = Vec::new();
    let mut consumer = None;
    let mut keys = std::collections::BTreeSet::new();
    let mut schema = Vec::new();
    let mut writes = Vec::new();
    let mut reads = Vec::new();
    for field in &fields.named {
        let ident = field.ident.as_ref().unwrap();
        let ty = &field.ty;
        let (rename, role) = attributes(field, entry)?;
        if matches!(role, Role::Flatten) {
            schema.push(quote! { <#ty as ::spelter_worker::WorkerBindings>::FIELDS });
            writes.push(quote! {
                bindings.extend(<#ty as ::spelter_worker::WorkerBindings>::into_bindings(self.#ident));
            });
            reads.push(quote! {
                #ident: <#ty as ::spelter_worker::WorkerBindings>::from_env(env)?
            });
            continue;
        }
        let key = rename.unwrap_or_else(|| {
            ident
                .to_string()
                .trim_start_matches("r#")
                .to_ascii_uppercase()
        });
        if key.is_empty()
            || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || !keys.insert(key.clone())
        {
            return Err(Error::new(
                ident.span(),
                format!("invalid or repeated Worker binding {key:?}"),
            ));
        }
        let kind = match role {
            Role::Consumer => {
                if consumer.replace(ty).is_some() {
                    return Err(Error::new(
                        ident.span(),
                        "only one queue consumer is supported per Worker",
                    ));
                }
                quote!(<#ty as ::spelter_worker::QueueBinding>::CONSUMER_KIND)
            }
            Role::Service(target) => {
                services.push(quote! { (#key, &<#target as ::spelter_worker::Worker>::SOURCE) });
                quote!(<#ty as ::spelter_worker::ServiceBinding>::SERVICE_KIND)
            }
            Role::Field => quote!(<#ty as ::spelter_worker::Field>::KIND),
            Role::Flatten => unreachable!(),
        };
        schema.push(quote! { #key, "=", #kind, "\n" });
        writes.push(quote! {
            bindings.insert(#key.to_owned(), <#ty as ::spelter_worker::Field>::bind(self.#ident));
        });
        reads.push(quote! {
            #ident: <#ty as ::spelter_worker::Field>::read(env, #key)?
        });
    }
    let handler = entry.then(|| entrypoint(name, &services, consumer));
    Ok(quote! {
        #handler
        const _: () = {
            const ROWS: &str = <#name as ::spelter_worker::WorkerBindings>::FIELDS;
            ::spelter_worker::assert_unique(&::spelter_worker::const_str::split_lines!(ROWS));
        };
        impl ::spelter_worker::WorkerBindings for #name {
            const FIELDS: &'static str = ::spelter_worker::const_str::concat!("", #(#schema),*);

            #[cfg(not(target_arch = "wasm32"))]
            fn into_bindings(self) -> ::std::collections::BTreeMap<::std::string::String, ::spelter_worker::Binding> {
                #[allow(unused_mut)]
                let mut bindings = ::std::collections::BTreeMap::new();
                #(#writes)*
                bindings
            }
            #[cfg(target_arch = "wasm32")]
            fn from_env(env: &::spelter_worker::Env) -> ::spelter_worker::Result<Self> {
                Ok(Self { #(#reads),* })
            }
        }
    })
}
