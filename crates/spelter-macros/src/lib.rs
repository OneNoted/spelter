//! Procedural macros for spelter. Use them through the `spelter` crate.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::parse::{Parse, ParseStream};
use syn::spanned::Spanned;
use syn::{
    Attribute, DeriveInput, Error, Field, Fields, GenericArgument, Ident, LitStr, PathArguments,
    Result, Token, Type, parse_macro_input,
};

/// The arguments of `#[resource("Type.Name", attrs = Attrs, provider = Provider)]`.
struct ResourceArgs {
    type_name: LitStr,
    attrs: Type,
    provider: Type,
}

impl Parse for ResourceArgs {
    fn parse(input: ParseStream) -> Result<Self> {
        let type_name: LitStr = input.parse().map_err(|error| {
            Error::new(
                error.span(),
                "expected the resource type name first, for example #[resource(\"AWS.S3.Bucket\", attrs = BucketAttrs, provider = Aws)]",
            )
        })?;
        let mut attrs = None;
        let mut provider = None;
        while input.peek(Token![,]) {
            input.parse::<Token![,]>()?;
            if input.is_empty() {
                break;
            }
            let key: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            match key.to_string().as_str() {
                "attrs" => attrs = Some(input.parse()?),
                "provider" => provider = Some(input.parse()?),
                other => {
                    return Err(Error::new(
                        key.span(),
                        format!("unknown option `{other}`; expected `attrs` or `provider`"),
                    ));
                }
            }
        }
        let attrs = attrs.ok_or_else(|| {
            Error::new(
                type_name.span(),
                "missing `attrs = ...`: the struct that holds this resource's output attributes",
            )
        })?;
        let provider = provider.ok_or_else(|| {
            Error::new(
                type_name.span(),
                "missing `provider = ...`: the type that implements `Provider` for this resource",
            )
        })?;
        Ok(ResourceArgs {
            type_name,
            attrs,
            provider,
        })
    }
}

/// The `#[prop(...)]` flags on one field.
#[derive(Default)]
struct PropFlags {
    required: bool,
    immutable: bool,
}

fn take_prop_flags(field: &mut Field) -> Result<PropFlags> {
    let mut flags = PropFlags::default();
    let mut kept = Vec::new();
    for attribute in field.attrs.drain(..) {
        if !attribute.path().is_ident("prop") {
            kept.push(attribute);
            continue;
        }
        attribute.parse_nested_meta(|meta| {
            if meta.path.is_ident("required") {
                flags.required = true;
            } else if meta.path.is_ident("immutable") {
                flags.immutable = true;
            } else {
                return Err(meta.error("expected `required` or `immutable`"));
            }
            Ok(())
        })?;
    }
    field.attrs = kept;
    Ok(flags)
}

fn doc_attributes(attributes: &[Attribute]) -> Vec<Attribute> {
    attributes
        .iter()
        .filter(|attribute| attribute.path().is_ident("doc"))
        .cloned()
        .collect()
}

/// The type arguments of `Name<A, B>` if `ty` is a path ending in `Name`.
fn generic_arguments<'a>(ty: &'a Type, names: &[&str]) -> Option<Vec<&'a Type>> {
    let Type::Path(path) = ty else {
        return None;
    };
    let segment = path.path.segments.last()?;
    if !names.iter().any(|name| segment.ident == name) {
        return None;
    }
    let PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return None;
    };
    Some(
        arguments
            .args
            .iter()
            .filter_map(|argument| match argument {
                GenericArgument::Type(ty) => Some(ty),
                _ => None,
            })
            .collect(),
    )
}

/// True for `Secret` and `Secret<T>`.
fn is_secret(ty: &Type) -> bool {
    let Type::Path(path) = ty else {
        return false;
    };
    path.path
        .segments
        .last()
        .is_some_and(|segment| segment.ident == "Secret")
}

fn named_fields<'a>(
    item: &'a mut DeriveInput,
    macro_name: &str,
) -> Result<&'a mut syn::FieldsNamed> {
    if !item.generics.params.is_empty() {
        return Err(Error::new(
            item.generics.span(),
            format!("#[{macro_name}] does not support generic structs"),
        ));
    }
    let span = item.span();
    let syn::Data::Struct(data) = &mut item.data else {
        return Err(Error::new(
            span,
            format!(
                "#[{macro_name}] needs a struct with named fields, for example `struct Bucket {{}}`"
            ),
        ));
    };
    match &mut data.fields {
        Fields::Named(fields) => Ok(fields),
        other => Err(Error::new(
            other.span(),
            format!(
                "#[{macro_name}] needs a struct with named fields, for example `struct Bucket {{}}`"
            ),
        )),
    }
}

/// Declare a resource type from its props.
///
/// ```ignore
/// #[spelter::resource("Acme.Widget", attrs = WidgetAttrs, provider = Acme)]
/// pub struct Widget {
///     /// Changing the region replaces the widget.
///     #[prop(required, immutable)]
///     pub region: String,
///     pub size: Option<u32>,
///     pub token: Option<Secret>,
/// }
/// ```
///
/// Write the fields as the provider reads them: plain values. The macro
/// turns the struct into three things.
///
/// - `Widget`, what a program declares: `Widget::new("Main", "eu").size(3)`.
///   `new` takes the ID and the required props, and there is one setter
///   per other prop. Every one accepts a plain value or an output of
///   another resource.
/// - `WidgetProps`, what the provider reads: the fields as written, every
///   value filled in. It never holds a secret, so it is the same in a
///   plan, in a deploy and when read back from state.
/// - `WidgetSecrets`, if any field is a `Secret`: those fields. A provider
///   is handed them only while applying.
///
/// Field flags, written `#[prop(...)]`:
///
/// - `required`: an argument of `new` instead of a setter.
/// - `immutable`: a change replaces the resource instead of updating it.
///
/// Options after the type name:
///
/// - `attrs = Type` (required): the output attributes, declared with
///   `#[spelter::attrs]`.
/// - `provider = Type` (required): the type that implements
///   `spelter::Provider` for this resource. The resource must be in that
///   provider's `spelter::manages!` list.
#[proc_macro_attribute]
pub fn resource(arguments: TokenStream, input: TokenStream) -> TokenStream {
    let arguments = parse_macro_input!(arguments as ResourceArgs);
    let item = parse_macro_input!(input as DeriveInput);
    expand_resource(arguments, item)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn expand_resource(arguments: ResourceArgs, mut item: DeriveInput) -> Result<TokenStream2> {
    let name = item.ident.clone();
    let visibility = item.vis.clone();
    let struct_docs = doc_attributes(&item.attrs);
    let props_name = format_ident!("{}Props", name);
    let secrets_name = format_ident!("{}Secrets", name);
    let fields = named_fields(&mut item, "resource")?;

    let mut constructor_parameters = Vec::new();
    let mut constructor_sets = Vec::new();
    let mut setters = Vec::new();
    let mut immutable = Vec::new();
    let mut prop_fields = Vec::new();
    let mut secret_fields = Vec::new();

    for field in fields.named.iter_mut() {
        let flags = take_prop_flags(field)?;
        let ident = field.ident.clone().expect("named field");
        let key = ident.to_string();
        let key = key.strip_prefix("r#").unwrap_or(&key).to_string();
        let ty = field.ty.clone();
        let field_visibility = field.vis.clone();
        let docs = doc_attributes(&field.attrs);
        let optional = generic_arguments(&ty, &["Option"]).map(|inner| inner[0].clone());
        let secret = is_secret(optional.as_ref().unwrap_or(&ty));

        if flags.immutable {
            if secret {
                return Err(Error::new(
                    ident.span(),
                    "a secret cannot be `immutable`: state does not hold it, so a replacement could not be told from an update",
                ));
            }
            immutable.push(key.clone());
        }

        if flags.required {
            if optional.is_some() {
                return Err(Error::new(
                    ident.span(),
                    "a `required` prop cannot be an `Option`",
                ));
            }
            constructor_parameters
                .push(quote!(#ident: impl ::core::convert::Into<::spelter::Input<#ty>>));
            constructor_sets.push(quote!(declaration.set::<#ty>(#key, #ident);));
            let stored = quote!(#(#docs)* #field_visibility #ident: #ty);
            if secret {
                secret_fields.push(stored);
            } else {
                prop_fields.push(stored);
            }
            continue;
        }

        if secret {
            let Some(inner) = &optional else {
                return Err(Error::new(
                    ident.span(),
                    "a secret prop must be `Option<Secret<..>>`, or `#[prop(required)]`",
                ));
            };
            secret_fields.push(quote! {
                #(#docs)*
                #[serde(default)]
                #field_visibility #ident: #ty
            });
            setters.push(quote! {
                #(#docs)*
                pub fn #ident(mut self, value: impl ::core::convert::Into<::spelter::Input<#inner>>) -> Self {
                    self.declaration.set::<#inner>(#key, value);
                    self
                }
            });
            continue;
        }

        prop_fields.push(quote! {
            #(#docs)*
            #[serde(default)]
            #field_visibility #ident: #ty
        });
        let setter = if let Some(inner) = &optional {
            quote! {
                #(#docs)*
                pub fn #ident(mut self, value: impl ::core::convert::Into<::spelter::Input<#inner>>) -> Self {
                    self.declaration.set::<#inner>(#key, value);
                    self
                }
            }
        } else if let Some(inner) = generic_arguments(&ty, &["Vec"]) {
            let inner = inner[0];
            quote! {
                #(#docs)*
                pub fn #ident<Item: ::core::convert::Into<::spelter::Input<#inner>>>(
                    mut self,
                    values: impl ::core::iter::IntoIterator<Item = Item>,
                ) -> Self {
                    self.declaration.set(#key, ::spelter::Input::<::std::vec::Vec<#inner>>::list(values));
                    self
                }
            }
        } else if let Some(inner) =
            generic_arguments(&ty, &["BTreeMap", "HashMap"]).filter(|inner| inner.len() == 2)
        {
            let value = inner[1];
            quote! {
                #(#docs)*
                pub fn #ident<Key: ::core::convert::Into<::std::string::String>, Value: ::core::convert::Into<::spelter::Input<#value>>>(
                    mut self,
                    entries: impl ::core::iter::IntoIterator<Item = (Key, Value)>,
                ) -> Self {
                    self.declaration.set(
                        #key,
                        ::spelter::Input::<::std::collections::BTreeMap<::std::string::String, #value>>::map(entries),
                    );
                    self
                }
            }
        } else {
            quote! {
                #(#docs)*
                pub fn #ident(mut self, value: impl ::core::convert::Into<::spelter::Input<#ty>>) -> Self {
                    self.declaration.set::<#ty>(#key, value);
                    self
                }
            }
        };
        setters.push(setter);
    }

    let type_name = &arguments.type_name;
    let attrs = &arguments.attrs;
    let provider = &arguments.provider;
    let new_doc = format!(
        "Declare a `{}` with this ID: its name within the stack.",
        type_name.value()
    );
    let props_doc = format!("The props of a [`{name}`] as its provider reads them.");
    let secrets_doc = format!(
        "The secret props of a [`{name}`]. Its provider is handed them only while applying."
    );
    let (secrets_struct, secrets_type, secrets_body) = if secret_fields.is_empty() {
        (
            quote!(),
            quote!(()),
            quote! {
                let _ = props;
                ::core::result::Result::Ok(())
            },
        )
    } else {
        (
            quote! {
                #[doc = #secrets_doc]
                #[derive(Clone, Debug, ::spelter::serde::Deserialize)]
                #[serde(crate = "::spelter::serde")]
                #visibility struct #secrets_name {
                    #(#secret_fields,)*
                }
            },
            quote!(#secrets_name),
            quote!(props.into_typed()),
        )
    };

    Ok(quote! {
        #(#struct_docs)*
        #[derive(Clone, Debug)]
        #visibility struct #name {
            declaration: ::spelter::Declaration,
        }

        #[doc = #props_doc]
        #[derive(Clone, Debug, ::spelter::serde::Deserialize)]
        #[serde(crate = "::spelter::serde")]
        #visibility struct #props_name {
            #(#prop_fields,)*
        }

        #secrets_struct

        impl #name {
            #[doc = #new_doc]
            pub fn new(id: impl ::core::convert::Into<::std::string::String> #(, #constructor_parameters)*) -> Self {
                #[allow(unused_mut)]
                let mut declaration = ::spelter::Declaration::new(id);
                #(#constructor_sets)*
                Self { declaration }
            }

            #(#setters)*
        }

        impl ::spelter::Resource for #name {
            const TYPE: &'static str = #type_name;
            const ORIGIN: &'static str = ::core::env!("CARGO_PKG_NAME");
            type Props = #props_name;
            type Secrets = #secrets_type;
            type Attrs = #attrs;
            type Provider = #provider;

            fn declaration(&self) -> &::spelter::Declaration {
                &self.declaration
            }

            fn declaration_mut(&mut self) -> &mut ::spelter::Declaration {
                &mut self.declaration
            }

            fn secrets(props: ::spelter::Data) -> ::spelter::Result<Self::Secrets> {
                #secrets_body
            }

            fn immutable_props() -> &'static [&'static str] {
                &[#(#immutable),*]
            }
        }

        ::spelter::__listed!(#name);
    })
}

/// Declare the output attributes of a resource.
///
/// ```ignore
/// #[spelter::attrs]
/// pub struct WidgetAttrs {
///     pub widget_id: String,
///     pub url: String,
/// }
/// ```
///
/// The macro derives `Clone`, `Debug`, `Serialize` and `Deserialize`,
/// implements `spelter::Attrs`, and generates `WidgetAttrsOutputs`: the
/// same fields, each an `Output`. A resource handle dereferences to that
/// struct, which is what makes `widget.url` an `Output<String>`.
///
/// For a direct `Secret<T>` or `Option<Secret<T>>` field, the macro also
/// creates `PublicWidgetAttrs` with just the public fields. Use it for
/// observation, planning and listing. The authenticated value is available
/// during an in-place update through `Apply::prior`.
///
/// Keep the original field names. Output references use the Rust names.
#[proc_macro_attribute]
pub fn attrs(arguments: TokenStream, input: TokenStream) -> TokenStream {
    if !arguments.is_empty() {
        return Error::new(
            TokenStream2::from(arguments).span(),
            "#[attrs] takes no arguments",
        )
        .into_compile_error()
        .into();
    }
    let item = parse_macro_input!(input as DeriveInput);
    expand_attrs(item)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn expand_attrs(mut item: DeriveInput) -> Result<TokenStream2> {
    let name = item.ident.clone();
    let visibility = item.vis.clone();
    let outputs_name = format_ident!("{}Outputs", name);
    let fields = named_fields(&mut item, "attrs")?;

    let mut output_fields = Vec::new();
    let mut output_values = Vec::new();
    let mut names = Vec::new();
    let mut private = Vec::new();
    let mut public = Vec::new();
    let mut inserts = Vec::new();
    for field in fields.named.iter_mut() {
        let ident = field.ident.clone().expect("named field");
        let key = ident.to_string();
        let key = key.strip_prefix("r#").unwrap_or(&key).to_string();
        let ty = &field.ty;
        names.push(key.clone());
        let opt = generic_arguments(ty, &["Option"]).map(|inner| inner[0].clone());
        if is_secret(opt.as_ref().unwrap_or(ty)) {
            field
                .attrs
                .push(syn::parse_quote!(#[serde(skip_serializing)]));
            private.push(key.clone());
            let wrapped = quote! {
                ::spelter::Data::Leaf(::spelter::Hidden::try_from(secret)?)
            };
            let leaf = if opt.is_some() {
                quote! { match self.#ident {
                    Some(secret) => #wrapped,
                    None => ::spelter::Data::Null,
                } }
            } else {
                quote! {{ let secret = self.#ident; #wrapped }}
            };
            inserts.push(quote! { fields.insert(#key.to_owned(), #leaf); });
        } else {
            public.push(field.clone());
        }
        let field_visibility = &field.vis;
        let docs = doc_attributes(&field.attrs);
        output_fields.push(quote! {
            #(#docs)*
            #field_visibility #ident: ::spelter::Output<#ty>
        });
        output_values.push(quote!(#ident: attrs.field(#key)));
    }

    let private_data = (!private.is_empty()).then(|| {
        quote! {
            const PRIVATE: &'static [&'static str] = &[#(#private),*];
            fn into_data(self) -> ::spelter::Result<::spelter::Data> {
                let mut data = ::spelter::Data::from(::spelter::serde_json::to_value(&self)?);
                let ::spelter::Data::Map(fields) = &mut data else {
                    return Err(::spelter::Error::invalid("generated attributes must be an object"));
                };
                #(#inserts)*
                Ok(data)
            }
        }
    });
    // A provider can observe and compare public metadata without fetching
    // or inventing a value for a write-only credential.
    let (public_name, public_type) = if private.is_empty() {
        (name.clone(), quote! {})
    } else {
        let ident = format_ident!("Public{name}");
        let doc = format!("The public fields of [`{name}`] for observation and planning.");
        let definition = quote! {
            #[doc = #doc]
            #[derive(Clone, Debug, ::spelter::serde::Serialize, ::spelter::serde::Deserialize)]
            #[serde(crate = "::spelter::serde")]
            #visibility struct #ident {
                #(#public,)*
            }
        };
        (ident, definition)
    };
    let outputs_doc = format!("The fields of [`{name}`], each as an output.");
    Ok(quote! {
        #[derive(Clone, Debug, ::spelter::serde::Serialize, ::spelter::serde::Deserialize)]
        #[serde(crate = "::spelter::serde")]
        #item

        #public_type

        #[doc = #outputs_doc]
        #[derive(Clone, Debug)]
        #visibility struct #outputs_name {
            #(#output_fields,)*
        }

        impl ::spelter::Attrs for #name {
            type Outputs = #outputs_name;
            type Public = #public_name;
            const FIELDS: &'static [&'static str] = &[#(#names),*];
            #private_data

            fn outputs(attrs: &::spelter::Output<Self>) -> Self::Outputs {
                #outputs_name {
                    #(#output_values,)*
                }
            }
        }
    })
}

/// Make a struct of bindings a binding itself.
///
/// ```ignore
/// #[derive(Bindings)]
/// struct Api {
///     read: s3::GetObject<Notes>,
///     write: s3::PutObject<Notes>,
/// }
/// ```
///
/// Every field must implement `spelter::Bindings`: a single capability, a
/// tuple of them, or another struct that derives it. A field may also be a
/// type parameter, so a function can be written against a trait and given
/// any service that implements it. The struct is then everything a
/// function is given. While the stack is planned its fields say what the
/// function needs; inside the deployed function it is built, one client per
/// field, and passed to the handler.
#[proc_macro_derive(Bindings)]
pub fn derive_bindings(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand_bindings(input)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn expand_bindings(input: DeriveInput) -> Result<TokenStream2> {
    let name = &input.ident;
    let syn::Data::Struct(data) = &input.data else {
        return Err(Error::new(
            input.span(),
            "#[derive(Bindings)] needs a struct whose fields are bindings",
        ));
    };
    let Fields::Named(fields) = &data.fields else {
        return Err(Error::new(
            data.fields.span(),
            "#[derive(Bindings)] needs named fields, for example `struct Api { read: s3::GetObject<Notes> }`",
        ));
    };
    let types: Vec<&Type> = fields.named.iter().map(|field| &field.ty).collect();
    let idents: Vec<&Ident> = fields
        .named
        .iter()
        .map(|field| field.ident.as_ref().expect("named field"))
        .collect();
    let names: Vec<String> = idents
        .iter()
        .map(|ident| {
            let name = ident.to_string();
            name.strip_prefix("r#").unwrap_or(&name).to_string()
        })
        .collect();

    // Each field call carries the source span of the user's field. A
    // provider can then explain a grant down to its declaration in Rust.
    let fields: Vec<TokenStream2> = idents
        .iter()
        .zip(&names)
        .zip(&types)
        .map(|((field, name), ty)| {
            let origin = quote::quote_spanned!(field.span()=> ::core::panic::Location::caller());
            quote!(.field_at(#name, <#ty as ::spelter::Bindings<__Host>>::grant(cx)?, #origin))
        })
        .collect();

    // The struct's own parameters come first, so a function can be generic
    // over a service: `struct Api<S> { stock: S }`.
    let mut generics = input.generics.clone();
    generics
        .params
        .push(syn::parse_quote!(__Host: ::spelter::Host));
    let predicates = &mut generics.make_where_clause().predicates;
    for ty in &types {
        predicates.push(syn::parse_quote!(#ty: ::spelter::Bindings<__Host>));
    }
    let (impl_generics, _, where_clause) = generics.split_for_impl();
    let (_, ty_generics, _) = input.generics.split_for_impl();

    // A WebAssembly build records the fields it was compiled with, in the
    // same spelling as `CONTRACT`. A host compares them with what the
    // deployer declared, so a field that only one target has is caught
    // before the module is uploaded. The text names no values. `connect`
    // refers to the record, so the linker keeps it wherever the struct is
    // used, in a library as in the binary.
    let record = quote::format_ident!("__SPELTER_BINDINGS_{}", name);
    let evidence = quote! {
        #[cfg(target_arch = "wasm32")]
        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        #[used]
        #[unsafe(link_section = "spelter.bindings.v1")]
        static #record: [u8; {
            ::core::concat!(
                ::core::module_path!(), "::", ::core::stringify!(#name), "\n",
                #(#names, "=", ::core::stringify!(#types), "\n",)*
                "\0"
            ).len()
        }] = ::spelter::__contract_bytes(::core::concat!(
            ::core::module_path!(), "::", ::core::stringify!(#name), "\n",
            #(#names, "=", ::core::stringify!(#types), "\n",)*
            "\0"
        ));
    };
    let keep = quote! {
        #[cfg(target_arch = "wasm32")]
        ::core::hint::black_box(&#record);
    };

    // The struct's `Bindings` asks only that it implement `BindingFields`, and
    // what each field must be goes there. A field whose type does not
    // resolve then fails once, in that implementation, and leaves the
    // struct's `Bindings` whole: none of its signatures needs anything
    // worked out from the broken field.
    let mut outer = input.generics.clone();
    outer
        .params
        .push(syn::parse_quote!(__Host: ::spelter::Host));
    outer
        .make_where_clause()
        .predicates
        .push(syn::parse_quote!(Self: ::spelter::BindingFields<__Host>));
    let (outer_generics, _, outer_where) = outer.split_for_impl();
    let fields_impl = fields_impl(
        name,
        &impl_generics,
        &ty_generics,
        where_clause,
        &names,
        &types,
        &fields,
        &idents,
    );

    // Spanned at the struct's name for the reason `fields_impl` gives.
    let bindings_impl = quote::quote_spanned! {name.span()=>
        impl #outer_generics ::spelter::Bindings<__Host> for #name #ty_generics
        #outer_where
        {
            const CONTRACT: ::spelter::BindingContract =
                <Self as ::spelter::BindingFields<__Host>>::__CONTRACT;
            type Wiring = ::spelter::Group;

            fn grant(cx: &::spelter::Scope) -> ::spelter::Result<::spelter::Grant<__Host, ::spelter::Group>> {
                <Self as ::spelter::BindingFields<__Host>>::__grant(cx)
            }

            async fn connect(
                wiring: ::spelter::Group,
                env: &<__Host as ::spelter::Host>::Env,
            ) -> ::spelter::Result<Self> {
                #keep
                <Self as ::spelter::BindingFields<__Host>>::__connect(wiring, env).await
            }
        }
    };

    // A rule a host puts on what its code is given, such as a Website's
    // that a release can carry it, is kept by the struct when every field
    // keeps it. See `spelter::Keeps`.
    let mut kept = input.generics.clone();
    kept.params.push(syn::parse_quote!(__Rule));
    let kept_predicates = &mut kept.make_where_clause().predicates;
    for ty in &types {
        kept_predicates.push(syn::parse_quote!(#ty: ::spelter::Keeps<__Rule>));
    }
    let (kept_generics, _, kept_where) = kept.split_for_impl();
    let keeps_impl = quote::quote_spanned! {name.span()=>
        impl #kept_generics ::spelter::Keeps<__Rule> for #name #ty_generics #kept_where {}
    };

    Ok(quote! {
        #evidence
        #bindings_impl
        #fields_impl
        #keeps_impl
    })
}

/// The `BindingFields` implementation, spanned at the struct's name rather
/// than at the derive: rustc offers to implement by hand a trait whose
/// failing implementation a derive wrote, and this one is the derive's
/// alone. The message then names the field that is not a binding, and the
/// chain of requirements says only that the struct's fields must be.
#[allow(clippy::too_many_arguments)]
fn fields_impl(
    name: &Ident,
    impl_generics: &syn::ImplGenerics<'_>,
    ty_generics: &syn::TypeGenerics<'_>,
    where_clause: Option<&syn::WhereClause>,
    names: &[String],
    types: &[&syn::Type],
    fields: &[TokenStream2],
    idents: &[&Ident],
) -> TokenStream2 {
    quote::quote_spanned! {name.span()=>
        impl #impl_generics ::spelter::BindingFields<__Host> for #name #ty_generics
        #where_clause
        {
            const __CONTRACT: ::spelter::BindingContract = ::spelter::BindingContract::Fields(
                ::core::concat!(::core::module_path!(), "::", ::core::stringify!(#name)),
                &[#((#names, ::core::stringify!(#types), <#types as ::spelter::Bindings<__Host>>::CONTRACT),)*]
            );

            fn __grant(cx: &::spelter::Scope) -> ::spelter::Result<::spelter::Grant<__Host, ::spelter::Group>> {
                ::core::result::Result::Ok(
                    ::spelter::Grant::group() #(#fields)*
                )
            }

            fn __connect<'__env>(
                mut wiring: ::spelter::Group,
                env: &'__env <__Host as ::spelter::Host>::Env,
            ) -> ::spelter::futures::future::LocalBoxFuture<'__env, ::spelter::Result<Self>> {
                ::std::boxed::Box::pin(async move {
                    ::core::result::Result::Ok(Self {
                        #(#idents: <#types as ::spelter::Bindings<__Host>>::connect(wiring.take(#names)?, env).await?,)*
                    })
                })
            }
        }
    }
}

/// The key `declare!` gives a declared type: the 64-bit FNV-1a hash of its
/// name as a list of `::spelter::key::B0` and `B1`, lowest bit first. See
/// `spelter::key`.
#[doc(hidden)]
#[proc_macro]
pub fn __declaration_key(input: TokenStream) -> TokenStream {
    let name = parse_macro_input!(input as Ident).to_string();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let mut key = quote!(());
    for bit in (0..64).rev() {
        let bit = if hash >> bit & 1 == 1 {
            quote!(::spelter::key::B1)
        } else {
            quote!(::spelter::key::B0)
        };
        key = quote!((#bit, #key));
    }
    key.into()
}
