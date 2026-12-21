//! The `#[durable::object]` attribute of
//! [spelter-cloudflare](https://docs.rs/spelter-cloudflare), used as
//! `spelter_cloudflare::durable::object`.

use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::{ToTokens, format_ident, quote, quote_spanned};
use syn::spanned::Spanned;
use syn::{
    Attribute, Error, FnArg, GenericArgument, Ident, ImplItem, ImplItemFn, ItemImpl, Pat,
    PathArguments, ReceiverKind, ReturnType, Token, Type, Visibility,
};

/// Give a Durable Object class calls that a caller makes through a stub,
/// checked by the compiler on both sides. See `spelter_cloudflare::durable`.
#[proc_macro_attribute]
pub fn object(arguments: TokenStream, input: TokenStream) -> TokenStream {
    match expand(arguments.into(), input.into()) {
        Ok(expanded) => expanded.into(),
        Err(Refused { kept, error }) => {
            let error = error.into_compile_error();
            quote!(#kept #error).into()
        }
    }
}

struct Refused {
    kept: TokenStream2,
    error: Error,
}

impl From<Error> for Refused {
    fn from(error: Error) -> Self {
        Refused {
            kept: TokenStream2::new(),
            error,
        }
    }
}

struct Call {
    method: ImplItemFn,
    arguments: Vec<(Ident, Type)>,
    answer: Type,
}

fn expand(arguments: TokenStream2, input: TokenStream2) -> Result<TokenStream2, Refused> {
    let renamed = match arguments.is_empty() {
        true => None,
        false => Some(syn::parse2::<Renamed>(arguments)?.0),
    };
    let mut object: ItemImpl = syn::parse2(input)?;
    let class = class_of(&object)?;
    let mut errors: Vec<Error> = Vec::new();
    let mut calls = Vec::new();
    let mut kept = Vec::new();
    for item in std::mem::take(&mut object.items) {
        match item {
            ImplItem::Fn(mut method) => match marked(&mut method.attrs) {
                Ok(false) => kept.push(ImplItem::Fn(method)),
                Ok(true) => match call(method) {
                    Ok(call) => calls.push(call),
                    Err(error) => errors.push(error),
                },
                Err(error) => errors.push(error),
            },
            item => kept.push(item),
        }
    }
    if object.trait_.is_none() {
        errors.insert(
            0,
            Error::new(
                Span::call_site(),
                format!(
                    "#[durable::object] goes on the `impl durable::Object for {class}` block: put the calls there"
                ),
            ),
        );
    } else if !object.generics.params.is_empty() {
        let message = "a class with calls is not generic: give it a type of its own";
        errors.insert(0, Error::new_spanned(&object.generics, message));
    } else if calls.is_empty() && errors.is_empty() {
        errors.push(Error::new(
            Span::call_site(),
            format!(
                "#[durable::object] gives a class calls, and {class} has none: mark a method with #[call], or remove the attribute"
            ),
        ));
    }
    if let Some(first) = calls.first() {
        let vis = first.method.vis.to_token_stream().to_string();
        for call in &calls[1..] {
            if call.method.vis.to_token_stream().to_string() != vis {
                let shown = match &first.method.vis {
                    Visibility::Inherited => "no visibility".to_owned(),
                    vis => format!("`{}`", vis.to_token_stream()),
                };
                errors.push(Error::new_spanned(
                    &call.method.sig,
                    format!(
                        "the calls of a class make one trait, so they share one visibility: write the same as on {}, {shown}, on {}",
                        first.method.sig.ident, call.method.sig.ident
                    ),
                ));
            }
        }
    }
    object.items = kept;
    let object_path = quote!(::spelter_cloudflare::durable);
    let private = quote!(::spelter_cloudflare::durable::__private);
    let fetches =
        (object.items.iter()).any(|item| matches!(item, ImplItem::Fn(f) if f.sig.ident == "fetch"));
    if object.trait_.is_some() && !fetches {
        object.items.push(syn::parse_quote! {
            fn fetch(
                &self,
                _: &<Self as #object_path::Object>::Given,
                _: #private::Request,
            ) -> impl #private::Future<Output = #private::Result<#private::Response>> {
                async { Err(#private::no_fetch(<Self as #object_path::Object>::CLASS)) }
            }
        });
    }
    if let Some(mut error) = errors.pop() {
        for earlier in errors.into_iter().rev() {
            let mut combined = earlier;
            combined.combine(error);
            error = combined;
        }
        return Err(Refused {
            kept: object.into_token_stream(),
            error,
        });
    }
    let vis = calls[0].method.vis.clone();
    let calls_trait = renamed.unwrap_or_else(|| format_ident!("{class}Calls"));
    let names: Vec<String> = (calls.iter())
        .map(|call| call.method.sig.ident.to_string())
        .collect();
    let arms = calls.iter().zip(&names).map(|(call, name)| {
        let method = &call.method.sig.ident;
        let (bound, types): (Vec<_>, Vec<_>) = call.arguments.iter().cloned().unzip();
        let read = quote_spanned! {call.method.sig.inputs.span()=>
            #private::arguments::<(#(#types,)*)>(arguments)
        };
        let answered = quote_spanned! {call.answer.span()=>
            #private::answer(self.#method(given, #(#bound),*).await)
        };
        quote! {
            #name => match #read {
                Ok((#(#bound,)*)) => #answered,
                Err(unread) => unread,
            },
        }
    });
    object.items.push(syn::parse_quote! {
        #[doc(hidden)]
        const CALLS: &'static [&'static str] = &[#(#names),*];
    });
    object.items.push(syn::parse_quote! {
        #[doc(hidden)]
        fn __call<'a>(
            &'a self,
            given: &'a <Self as #object_path::Object>::Given,
            name: &'a str,
            arguments: &'a str,
        ) -> impl #private::Future<Output = #private::Outcome> + 'a {
            async move {
                match name {
                    #(#arms)*
                    _ => #private::Outcome::Unknown,
                }
            }
        }
    });
    let signatures: Vec<TokenStream2> = (calls.iter())
        .map(|call| {
            let method = &call.method.sig.ident;
            let answer = &call.answer;
            let arguments = call.arguments.iter().map(|(name, ty)| quote!(#name: #ty));
            quote! {
                fn #method(&self, #(#arguments),*) -> impl #private::Future<Output = #private::Result<#answer>>
            }
        })
        .collect();
    let declared = calls.iter().zip(&signatures).map(|(call, signature)| {
        let docs = call
            .method
            .attrs
            .iter()
            .filter(|a| a.path().is_ident("doc"));
        quote!(#(#docs)* #signature;)
    });
    let made = calls
        .iter()
        .zip(&signatures)
        .zip(&names)
        .map(|((call, signature), name)| {
            let bound = call.arguments.iter().map(|(name, _)| name);
            quote!(#signature { #private::call(self, #name, (#(#bound,)*)) })
        });
    let methods = calls.iter().map(|call| &call.method);
    let doc = format!(" The calls of the Durable Object class [`{class}`], made through a stub.");
    Ok(quote! {
        #object
        impl #class {
            #(#methods)*
        }
        #[doc = #doc]
        #vis trait #calls_trait {
            #(#declared)*
        }
        impl #calls_trait for #object_path::Stub<#class> {
            #(#made)*
        }
    })
}

struct Renamed(Ident);

impl syn::parse::Parse for Renamed {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        let key: Ident = input.parse()?;
        if key != "calls" {
            let message = "#[durable::object] takes only the name of its calls trait: write #[durable::object(calls = RoomApi)]";
            return Err(Error::new(key.span(), message));
        }
        input.parse::<Token![=]>()?;
        Ok(Renamed(input.parse()?))
    }
}

fn class_of(object: &ItemImpl) -> syn::Result<Ident> {
    if let Type::Path(path) = &*object.self_ty
        && path.qself.is_none()
        && let Some(last) = path.path.segments.last()
        && last.arguments.is_empty()
    {
        return Ok(last.ident.clone());
    }
    let message = "a class with calls is a type named by a path: give it a type of its own";
    Err(Error::new_spanned(&object.self_ty, message))
}

fn marked(attrs: &mut Vec<Attribute>) -> syn::Result<bool> {
    let Some(index) = attrs.iter().position(|a| a.path().is_ident("call")) else {
        return Ok(false);
    };
    let attr = attrs.remove(index);
    if !matches!(attr.meta, syn::Meta::Path(_)) {
        return Err(Error::new_spanned(
            attr,
            "#[call] takes nothing: write #[call]",
        ));
    }
    Ok(true)
}

fn call(method: ImplItemFn) -> syn::Result<Call> {
    let sig = &method.sig;
    let name = &sig.ident;
    let at = |message: String| Err(Error::new_spanned(sig, message));
    if sig.asyncness.is_none() {
        return at(format!(
            "the call {name} is not async: write `async fn {name}(&self, given: &Given, …) -> Result<T>`"
        ));
    }
    if !sig.generics.params.is_empty() || sig.generics.where_clause.is_some() {
        return at(format!(
            "the call {name} is generic: give its arguments and its answer concrete types"
        ));
    }
    if name == "fetch" || name == "id" {
        return at(format!(
            "a stub already has `{name}`: give the call another name"
        ));
    }
    let mut inputs = sig.inputs.iter();
    let by_reference = |input: Option<&FnArg>| {
        matches!(input, Some(FnArg::Receiver(r))
            if r.mutability.is_none() && matches!(r.kind, ReceiverKind::Reference(_, _, None)))
    };
    if !by_reference(inputs.next()) {
        return at(format!(
            "the call {name} takes `&self` first: write `async fn {name}(&self, given: &Given, …)`"
        ));
    }
    let given = matches!(inputs.next(), Some(FnArg::Typed(t))
        if matches!(&*t.ty, Type::Reference(r) if r.mutability.is_none()));
    if !given {
        return at(format!(
            "the call {name} takes what its class is given second: write `async fn {name}(&self, given: &Given, …)`"
        ));
    }
    let mut arguments = Vec::new();
    for (index, input) in inputs.enumerate() {
        let FnArg::Typed(typed) = input else {
            unreachable!("a receiver comes first");
        };
        let bound = match &*typed.pat {
            Pat::Ident(pat) if pat.by_ref.is_none() && pat.subpat.is_none() => pat.ident.clone(),
            _ => format_ident!("argument{index}"),
        };
        if borrowed(&typed.ty) {
            return at(format!(
                "the argument {bound} of the call {name} is borrowed, and a call's arguments travel as values: write an owned type, such as String for &str"
            ));
        }
        arguments.push((bound, (*typed.ty).clone()));
    }
    let answer = match &sig.output {
        ReturnType::Default => {
            return at(format!(
                "the call {name} answers nothing: write `-> Result<()>`, or what it answers"
            ));
        }
        ReturnType::Type(_, ty) => match answered(ty) {
            Some(answer) => answer,
            None => {
                return at(format!(
                    "the call {name} answers a value, not a Result: write `-> Result<{}>`",
                    shown(ty)
                ));
            }
        },
    };
    if borrowed(&answer) {
        return at(format!(
            "the call {name} answers a borrowed value, and an answer travels as a value: write an owned type, such as String for &str"
        ));
    }
    Ok(Call {
        method,
        arguments,
        answer,
    })
}

fn shown(ty: &Type) -> String {
    let mut text = ty.to_token_stream().to_string();
    for (spaced, tight) in [
        (" < ", "<"),
        (" >", ">"),
        (" :: ", "::"),
        (" ,", ","),
        ("& ", "&"),
    ] {
        text = text.replace(spaced, tight);
    }
    text
}

fn answered(ty: &Type) -> Option<Type> {
    let Type::Path(path) = ty else {
        return None;
    };
    let last = path.path.segments.last()?;
    let PathArguments::AngleBracketed(arguments) = &last.arguments else {
        return None;
    };
    match (
        last.ident == "Result",
        arguments.args.len(),
        arguments.args.first(),
    ) {
        (true, 1, Some(GenericArgument::Type(answer))) => Some(answer.clone()),
        _ => None,
    }
}

fn borrowed(ty: &Type) -> bool {
    match ty {
        Type::Reference(_) | Type::ImplTrait(_) => true,
        Type::Paren(inner) => borrowed(&inner.elem),
        Type::Tuple(tuple) => tuple.elems.iter().any(borrowed),
        Type::Array(array) => borrowed(&array.elem),
        Type::Slice(_) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    const ROOM: &str = r#"
impl durable::Object for Room {
    const CLASS: &'static str = "Room";
    type Given = ChatDeps;

    async fn start(state: State, _: &ChatDeps) -> Result<Self> {
        Ok(Room { state })
    }

    /// Say a line in the room.
    #[call]
    pub async fn say(&self, _: &ChatDeps, line: String) -> Result<u64> {
        Ok(1)
    }

    #[call]
    pub async fn said(&self, given: &ChatDeps, n: u32, mut from: Option<u64>) -> spelter::Result<Vec<String>> {
        Ok(vec![])
    }
}
"#;

    fn expanded(arguments: &str, input: &str) -> syn::File {
        let arguments = TokenStream2::from_str(arguments).unwrap();
        let Ok(output) = expand(arguments, TokenStream2::from_str(input).unwrap()) else {
            panic!("refused");
        };
        syn::parse2(output).unwrap()
    }

    fn refused(input: &str) -> (String, usize) {
        let input = TokenStream2::from_str(input).unwrap();
        let Err(refused) = expand(TokenStream2::new(), input) else {
            panic!("expanded");
        };
        let error = refused.error;
        (error.to_string(), error.span().start().line)
    }

    fn names(items: &[syn::ImplItem]) -> Vec<String> {
        (items.iter())
            .map(|item| match item {
                syn::ImplItem::Fn(f) => f.sig.ident.to_string(),
                syn::ImplItem::Const(c) => c.ident.to_string(),
                syn::ImplItem::Type(t) => t.ident.to_string(),
                _ => String::new(),
            })
            .collect()
    }

    #[test]
    fn calls_move_to_the_class_and_get_a_dispatcher_and_a_trait_on_the_stub() {
        let file = expanded("", ROOM);
        let [
            syn::Item::Impl(object),
            syn::Item::Impl(class),
            syn::Item::Trait(calls),
            syn::Item::Impl(stub),
        ] = &file.items[..]
        else {
            panic!("{} items", file.items.len());
        };
        assert!(object.trait_.is_some());
        assert_eq!(
            names(&object.items),
            ["CLASS", "Given", "start", "fetch", "CALLS", "__call"]
        );
        assert!(class.trait_.is_none());
        assert_eq!(names(&class.items), ["say", "said"]);
        let syn::ImplItem::Fn(say) = &class.items[0] else {
            panic!()
        };
        assert!(say.attrs.iter().all(|a| !a.path().is_ident("call")));
        assert!(say.attrs.iter().any(|a| a.path().is_ident("doc")));
        assert_eq!(calls.ident, "RoomCalls");
        assert!(matches!(calls.vis, syn::Visibility::Public(_)));
        let signatures: Vec<String> = (calls.items.iter())
            .map(|item| match item {
                syn::TraitItem::Fn(f) => {
                    let inputs = &f.sig.inputs;
                    quote::quote!(#inputs).to_string()
                }
                _ => String::new(),
            })
            .collect();
        assert_eq!(
            signatures,
            [
                "& self , line : String",
                "& self , n : u32 , from : Option < u64 >"
            ]
        );
        let path = &stub.self_ty;
        assert_eq!(
            quote::quote!(#path).to_string(),
            ":: spelter_cloudflare :: durable :: Stub < Room >"
        );
        let fetching = ROOM.replace(
            "    /// Say a line in the room.",
            "    async fn fetch(&self, _: &ChatDeps, _: Request) -> Result<Response> { todo!() }\n\n    /// Say a line in the room.",
        );
        let [syn::Item::Impl(object), ..] = &expanded("", &fetching).items[..] else {
            panic!("no impl");
        };
        assert_eq!(
            names(&object.items),
            ["CLASS", "Given", "start", "fetch", "CALLS", "__call"]
        );
        let renamed = expanded("calls = RoomApi", ROOM);
        assert!(matches!(&renamed.items[2], syn::Item::Trait(t) if t.ident == "RoomApi"));
    }

    fn with_call(call: &str) -> String {
        format!(
            "impl durable::Object for Room {{\n    const CLASS: &'static str = \"Room\";\n    #[call]\n    {call}\n}}"
        )
    }

    #[test]
    fn a_refused_class_keeps_its_impl_without_the_calls_and_hears_every_refusal() {
        let input = with_call(
            "pub fn say(&self, _: &ChatDeps) -> Result<u64> { Ok(1) }\n    #[call]\n    pub async fn said(&self) -> Result<u64> { Ok(1) }",
        );
        let Err(refused) = expand(TokenStream2::new(), TokenStream2::from_str(&input).unwrap())
        else {
            panic!("expanded");
        };
        let kept: syn::ItemImpl = syn::parse2(refused.kept).unwrap();
        assert_eq!(names(&kept.items), ["CLASS", "fetch"]);
        let lines: Vec<usize> = (refused.error.into_iter())
            .map(|error| error.span().start().line)
            .collect();
        assert_eq!(lines, [4, 6]);
    }

    #[test]
    fn each_refusal_points_at_the_call_and_says_what_to_write() {
        let cases = [
            (
                "pub fn say(&self, _: &ChatDeps, line: String) -> Result<u64> { Ok(1) }",
                "the call say is not async: write `async fn say(&self, given: &Given, …) -> Result<T>`",
            ),
            (
                "pub async fn say(self, _: &ChatDeps) -> Result<u64> { Ok(1) }",
                "the call say takes `&self` first: write `async fn say(&self, given: &Given, …)`",
            ),
            (
                "pub async fn say(&mut self, _: &ChatDeps) -> Result<u64> { Ok(1) }",
                "the call say takes `&self` first: write `async fn say(&self, given: &Given, …)`",
            ),
            (
                "pub async fn say(&self, line: String) -> Result<u64> { Ok(1) }",
                "the call say takes what its class is given second: write `async fn say(&self, given: &Given, …)`",
            ),
            (
                "pub async fn say(&self, _: &ChatDeps, line: &str) -> Result<u64> { Ok(1) }",
                "the argument line of the call say is borrowed, and a call's arguments travel as values: write an owned type, such as String for &str",
            ),
            (
                "pub async fn say(&self, _: &ChatDeps) -> u64 { 1 }",
                "the call say answers a value, not a Result: write `-> Result<u64>`",
            ),
            (
                "pub async fn said(&self, _: &ChatDeps) -> Vec<Option<String>> { vec![] }",
                "the call said answers a value, not a Result: write `-> Result<Vec<Option<String>>>`",
            ),
            (
                "pub async fn say(&self, _: &ChatDeps) { }",
                "the call say answers nothing: write `-> Result<()>`, or what it answers",
            ),
            (
                "pub async fn say(&self, _: &ChatDeps) -> Result<&str> { Ok(\"\") }",
                "the call say answers a borrowed value, and an answer travels as a value: write an owned type, such as String for &str",
            ),
            (
                "pub async fn say<T>(&self, _: &ChatDeps, line: T) -> Result<u64> { Ok(1) }",
                "the call say is generic: give its arguments and its answer concrete types",
            ),
            (
                "pub async fn fetch(&self, _: &ChatDeps) -> Result<u64> { Ok(1) }",
                "a stub already has `fetch`: give the call another name",
            ),
            (
                "pub async fn id(&self, _: &ChatDeps) -> Result<u64> { Ok(1) }",
                "a stub already has `id`: give the call another name",
            ),
        ];
        for (call, says) in cases {
            let (message, line) = refused(&with_call(call));
            assert_eq!((message.as_str(), line), (says, 4), "{call}");
        }
        let mixed = with_call(
            "pub async fn say(&self, _: &ChatDeps) -> Result<u64> { Ok(1) }\n    #[call]\n    async fn said(&self, _: &ChatDeps) -> Result<u64> { Ok(1) }",
        );
        assert_eq!(
            refused(&mixed),
            (
                "the calls of a class make one trait, so they share one visibility: write the same as on say, `pub`, on said".to_owned(),
                6
            )
        );
        let none = "impl durable::Object for Room {\n    const CLASS: &'static str = \"Room\";\n}";
        assert_eq!(
            refused(none).0,
            "#[durable::object] gives a class calls, and Room has none: mark a method with #[call], or remove the attribute"
        );
        let inherent = "impl Room {\n    #[call]\n    pub async fn say(&self, _: &ChatDeps) -> Result<u64> { Ok(1) }\n}";
        assert_eq!(
            refused(inherent).0,
            "#[durable::object] goes on the `impl durable::Object for Room` block: put the calls there"
        );
        let argued = with_call("pub async fn say(&self, _: &ChatDeps) -> Result<u64> { Ok(1) }")
            .replace("#[call]", "#[call(name)]");
        assert_eq!(
            refused(&argued),
            ("#[call] takes nothing: write #[call]".to_owned(), 3)
        );
    }
}
