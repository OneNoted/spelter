//! Procedural macros for spelter. Use them through the `spelter` crate.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::parse::{Parse, ParseStream};
use syn::spanned::Spanned;
use syn::{
    Attribute, DeriveInput, Error, Field, Fields, GenericArgument, Ident, ItemStruct, LitStr, Path,
    PathArguments, Result, Token, Type, parse_macro_input,
};

/// The arguments of `#[resource("Type.Name", attrs = Attrs, binding = Binding, hooks = path)]`.
struct ResourceArgs {
    type_name: LitStr,
    attrs: Type,
    provider: Type,
    binding: Option<Type>,
    hooks: Option<Path>,
}

impl Parse for ResourceArgs {
    fn parse(input: ParseStream) -> Result<Self> {
        let type_name: LitStr = input.parse().map_err(|error| {
            Error::new(
                error.span(),
                "expected the resource type name first, for example #[resource(\"AWS.S3.Bucket\", attrs = BucketAttrs)]",
            )
        })?;
        let mut attrs = None;
        let mut provider = None;
        let mut binding = None;
        let mut hooks = None;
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
                "binding" => binding = Some(input.parse()?),
                "hooks" => hooks = Some(input.parse()?),
                other => {
                    return Err(Error::new(
                        key.span(),
                        format!(
                            "unknown option `{other}`; expected `attrs`, `provider`, `binding` or `hooks`"
                        ),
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
            binding,
            hooks,
        })
    }
}

/// The `#[prop(...)]` flags on one field.
#[derive(Default)]
struct PropFlags {
    required: bool,
    immutable: bool,
    skip: bool,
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
            } else if meta.path.is_ident("skip") {
                flags.skip = true;
            } else {
                return Err(meta.error("expected `required`, `immutable` or `skip`"));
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

fn named_fields<'a>(
    item: &'a mut ItemStruct,
    macro_name: &str,
) -> Result<&'a mut syn::FieldsNamed> {
    if !item.generics.params.is_empty() {
        return Err(Error::new(
            item.generics.span(),
            format!("#[{macro_name}] does not support generic structs"),
        ));
    }
    match &mut item.fields {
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
///     pub region: Input<String>,
///     pub size: Option<Input<u32>>,
/// }
/// ```
///
/// The struct's fields are the input props. The macro derives `Clone`,
/// `Debug`, `Serialize` and `Deserialize`, implements `spelter::Resource`,
/// and generates `Widget::new(id, region)` plus one setter per optional
/// prop, so a declaration reads `Widget::new("Main", "eu").size(3)`.
///
/// Field flags, written `#[prop(...)]`:
///
/// - `required`: an argument of `new` instead of a setter.
/// - `immutable`: a change replaces the resource instead of updating it.
/// - `skip`: not a prop; left out of state and diffs. The type needs
///   `Default`.
///
/// Options after the type name:
///
/// - `attrs = Type` (required): the output attributes, declared with
///   `#[spelter::attrs]`.
/// - `provider = Type` (required): the type that implements
///   `spelter::Provider` for this resource. A stack must hold one to
///   declare the resource, and the compiler checks that it does.
/// - `binding = Type`: what other resources may attach to this one.
/// - `hooks = path`: a `fn(&Self) -> spelter::Hooks`, for resources that
///   carry code.
#[proc_macro_attribute]
pub fn resource(arguments: TokenStream, input: TokenStream) -> TokenStream {
    let arguments = parse_macro_input!(arguments as ResourceArgs);
    let item = parse_macro_input!(input as ItemStruct);
    expand_resource(arguments, item)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn expand_resource(arguments: ResourceArgs, mut item: ItemStruct) -> Result<TokenStream2> {
    let name = item.ident.clone();
    let fields = named_fields(&mut item, "resource")?;

    let mut constructor_parameters = Vec::new();
    let mut constructor_fields = Vec::new();
    let mut setters = Vec::new();
    let mut immutable = Vec::new();

    for field in fields.named.iter_mut() {
        let flags = take_prop_flags(field)?;
        let ident = field.ident.clone().expect("named field");
        let ty = field.ty.clone();
        let docs = doc_attributes(&field.attrs);

        if flags.skip {
            field.attrs.push(syn::parse_quote!(#[serde(skip)]));
            constructor_fields.push(quote!(#ident: ::core::default::Default::default()));
            continue;
        }
        if flags.immutable {
            immutable.push(ident.to_string());
        }
        if flags.required {
            constructor_parameters.push(quote!(#ident: impl ::core::convert::Into<#ty>));
            constructor_fields.push(quote!(#ident: #ident.into()));
            continue;
        }

        constructor_fields.push(quote!(#ident: ::core::default::Default::default()));
        let setter = if let Some(inner) = generic_arguments(&ty, &["Option"]) {
            let inner = inner[0];
            field
                .attrs
                .push(syn::parse_quote!(#[serde(default, skip_serializing_if = "::core::option::Option::is_none")]));
            quote! {
                #(#docs)*
                pub fn #ident(mut self, value: impl ::core::convert::Into<#inner>) -> Self {
                    self.#ident = ::core::option::Option::Some(value.into());
                    self
                }
            }
        } else if let Some(inner) = generic_arguments(&ty, &["Vec"]) {
            let inner = inner[0];
            field.attrs.push(syn::parse_quote!(#[serde(default)]));
            quote! {
                #(#docs)*
                pub fn #ident<Item: ::core::convert::Into<#inner>>(
                    mut self,
                    values: impl ::core::iter::IntoIterator<Item = Item>,
                ) -> Self {
                    self.#ident = values.into_iter().map(::core::convert::Into::into).collect();
                    self
                }
            }
        } else if let Some(inner) =
            generic_arguments(&ty, &["BTreeMap", "HashMap"]).filter(|inner| inner.len() == 2)
        {
            let (key, value) = (inner[0], inner[1]);
            field.attrs.push(syn::parse_quote!(#[serde(default)]));
            quote! {
                #(#docs)*
                pub fn #ident<Key: ::core::convert::Into<#key>, Value: ::core::convert::Into<#value>>(
                    mut self,
                    entries: impl ::core::iter::IntoIterator<Item = (Key, Value)>,
                ) -> Self {
                    self.#ident = entries
                        .into_iter()
                        .map(|(key, value)| (key.into(), value.into()))
                        .collect();
                    self
                }
            }
        } else {
            field.attrs.push(syn::parse_quote!(#[serde(default)]));
            quote! {
                #(#docs)*
                pub fn #ident(mut self, value: impl ::core::convert::Into<#ty>) -> Self {
                    self.#ident = value.into();
                    self
                }
            }
        };
        setters.push(setter);
    }

    fields.named.insert(
        0,
        syn::parse_quote! {
            #[doc(hidden)]
            #[serde(skip)]
            pub __meta: ::spelter::Meta
        },
    );

    let type_name = &arguments.type_name;
    let attrs = &arguments.attrs;
    let provider = &arguments.provider;
    let binding = match &arguments.binding {
        Some(binding) => quote!(#binding),
        None => quote!(::spelter::NoBinding),
    };
    let hooks = arguments.hooks.as_ref().map(|path| {
        quote! {
            fn hooks(&self) -> ::spelter::Hooks {
                #path(self)
            }
        }
    });
    let new_doc = format!(
        "Declare a `{}` with this logical ID: its name within the stack.",
        type_name.value()
    );

    Ok(quote! {
        #[derive(Clone, Debug, ::spelter::serde::Serialize, ::spelter::serde::Deserialize)]
        #[serde(crate = "::spelter::serde")]
        #item

        impl #name {
            #[doc = #new_doc]
            pub fn new(id: impl ::core::convert::Into<::std::string::String> #(, #constructor_parameters)*) -> Self {
                Self {
                    __meta: ::spelter::Meta::new(id),
                    #(#constructor_fields,)*
                }
            }

            #(#setters)*
        }

        impl ::spelter::Resource for #name {
            const TYPE: &'static str = #type_name;
            type Attrs = #attrs;
            type Binding = #binding;
            type Provider = #provider;

            fn meta(&self) -> &::spelter::Meta {
                &self.__meta
            }

            fn meta_mut(&mut self) -> &mut ::spelter::Meta {
                &mut self.__meta
            }

            fn immutable_props() -> &'static [&'static str] {
                &[#(#immutable),*]
            }

            #hooks
        }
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
/// Do not rename fields with `#[serde(rename)]`; the outputs are looked up
/// by field name.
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
    let item = parse_macro_input!(input as ItemStruct);
    expand_attrs(item)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn expand_attrs(mut item: ItemStruct) -> Result<TokenStream2> {
    let name = item.ident.clone();
    let visibility = item.vis.clone();
    let outputs_name = format_ident!("{}Outputs", name);
    let fields = named_fields(&mut item, "attrs")?;

    let mut output_fields = Vec::new();
    let mut output_values = Vec::new();
    for field in fields.named.iter() {
        let ident = field.ident.clone().expect("named field");
        let key = ident.to_string();
        let key = key.strip_prefix("r#").unwrap_or(&key).to_string();
        let ty = &field.ty;
        let field_visibility = &field.vis;
        let docs = doc_attributes(&field.attrs);
        output_fields.push(quote! {
            #(#docs)*
            #field_visibility #ident: ::spelter::Output<#ty>
        });
        output_values.push(quote!(#ident: attrs.field(#key)));
    }

    let outputs_doc = format!("The fields of [`{name}`], each as an output.");
    Ok(quote! {
        #[derive(Clone, Debug, ::spelter::serde::Serialize, ::spelter::serde::Deserialize)]
        #[serde(crate = "::spelter::serde")]
        #item

        #[doc = #outputs_doc]
        #[derive(Clone, Debug)]
        #visibility struct #outputs_name {
            #(#output_fields,)*
        }

        impl ::spelter::Attrs for #name {
            type Outputs = #outputs_name;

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
/// any service that implements it. The struct is then
/// everything a function is given. While the stack is planned its fields
/// say what the function needs; inside the deployed function it is built,
/// one client per field, and passed to the handler.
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

    // The struct's own parameters come first, so a function can be generic
    // over a service: `struct Api<S> { stock: S }`.
    let mut generics = input.generics.clone();
    generics
        .params
        .push(syn::parse_quote!(__Host: ::spelter::Host));
    generics.params.push(syn::parse_quote!(__Providers));
    let predicates = &mut generics.make_where_clause().predicates;
    for ty in &types {
        predicates.push(syn::parse_quote!(#ty: ::spelter::Bindings<__Host, __Providers>));
    }
    let (impl_generics, _, where_clause) = generics.split_for_impl();
    let (_, ty_generics, _) = input.generics.split_for_impl();

    Ok(quote! {
        impl #impl_generics ::spelter::Bindings<__Host, __Providers> for #name #ty_generics
        #where_clause
        {
            fn attach(cx: &::spelter::Attach<'_, __Host, __Providers>) -> ::spelter::Result<()> {
                #(<#types as ::spelter::Bindings<__Host, __Providers>>::attach(cx)?;)*
                ::core::result::Result::Ok(())
            }

            async fn connect(cx: &::spelter::Connect<'_, __Host>) -> ::spelter::Result<Self> {
                ::core::result::Result::Ok(Self {
                    #(#idents: <#types as ::spelter::Bindings<__Host, __Providers>>::connect(cx).await?,)*
                })
            }
        }
    })
}
