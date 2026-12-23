//! The `#[durable::object]` and `#[worker::entrypoint]` attributes and `cron!` of
//! [spelter-cloudflare](https://docs.rs/spelter-cloudflare), used as
//! `spelter_cloudflare::durable::object`, `spelter_cloudflare::cron` and
//! `spelter_cloudflare::worker::entrypoint`.

use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::{ToTokens, format_ident, quote, quote_spanned};
use syn::ext::IdentExt;
use syn::parse::{ParseStream, Parser};
use syn::spanned::Spanned;
use syn::{
    Attribute, Error, FnArg, GenericArgument, Ident, ImplItem, ImplItemFn, ItemImpl, LitStr, Pat,
    PathArguments, ReceiverKind, ReturnType, Token, Type, Visibility,
};

/// Give a Durable Object class calls that a caller makes through a stub, and
/// jobs that it schedules for itself, checked by the compiler on both sides. See
/// `spelter_cloudflare::durable`.
#[proc_macro_attribute]
pub fn object(arguments: TokenStream, input: TokenStream) -> TokenStream {
    attribute(Mode::Object, arguments, input)
}

/// Give a Worker entrypoint calls that another Worker makes through a
/// binding, checked by the compiler on both sides. See
/// `spelter_cloudflare::worker::Entrypoint`.
#[proc_macro_attribute]
pub fn entrypoint(arguments: TokenStream, input: TokenStream) -> TokenStream {
    attribute(Mode::Entrypoint, arguments, input)
}

/// A schedule that the compiler has read: `cron!("0 9 * * MON-FRI")` is a `Cron`,
/// in UTC, and `cron!("0 9 * * MON-FRI", "Europe/Stockholm")` a `ZonedCron`. See
/// `spelter_cloudflare::cron`.
#[proc_macro]
pub fn cron(input: TokenStream) -> TokenStream {
    let literal = |input: ParseStream<'_>| {
        input.parse::<LitStr>().map_err(|error| {
            let says = "cron! takes text that the compiler can read: for an expression or a time zone known only while the program runs, write Cron::parse(expression)?.zone(name)";
            Error::new(error.span(), says)
        })
    };
    let read = |input: ParseStream<'_>| {
        let text = literal(input)?;
        let cron = quote_spanned!(text.span()=> ::spelter_cloudflare::cron);
        let (mut of, mut zone) = (quote!(Cron), quote!());
        if input.parse::<Option<Token![,]>>()?.is_some() && !input.is_empty() {
            let name = literal(input)?;
            if jiff_tzdb::get(&name.value()).is_none() {
                let says = format!(
                    "there is no time zone {:?}: write one such as Europe/Stockholm",
                    name.value()
                );
                return Err(Error::new(name.span(), says));
            }
            (of, zone) = (quote!(ZonedCron), quote!(.__in(#name)));
        }
        Ok(quote_spanned! {text.span()=>
            {
                const CRON: #cron::#of = #cron::Cron::__checked(#text) #zone;
                CRON
            }
        })
    };
    let read = read.parse(input);
    read.unwrap_or_else(Error::into_compile_error).into()
}

fn attribute(mode: Mode, arguments: TokenStream, input: TokenStream) -> TokenStream {
    match expand(mode, arguments.into(), input.into()) {
        Ok(expanded) => expanded.into(),
        Err(Refused { kept, error }) => {
            let error = error.into_compile_error();
            quote!(#kept #error).into()
        }
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Object,
    Entrypoint,
}

impl Mode {
    fn attribute(self) -> &'static str {
        match self {
            Mode::Object => "#[durable::object]",
            Mode::Entrypoint => "#[worker::entrypoint]",
        }
    }

    fn block(self) -> &'static str {
        match self {
            Mode::Object => "durable::Object",
            Mode::Entrypoint => "worker::Entrypoint",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Mode::Object => "a class",
            Mode::Entrypoint => "an entrypoint",
        }
    }

    fn module(self) -> TokenStream2 {
        match self {
            Mode::Object => quote!(::spelter_cloudflare::durable),
            Mode::Entrypoint => quote!(::spelter_cloudflare::worker),
        }
    }

    fn given(self, name: &Ident) -> String {
        match self {
            Mode::Object => format!("async fn {name}(&self, given: &Given, …)"),
            Mode::Entrypoint => format!("async fn {name}(given: &Given, …)"),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Call,
    Job,
}

impl Kind {
    fn word(self) -> &'static str {
        match self {
            Kind::Call => "call",
            Kind::Job => "job",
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
    shape: String,
}

fn expand(
    mode: Mode,
    arguments: TokenStream2,
    input: TokenStream2,
) -> Result<TokenStream2, Refused> {
    let renamed = match arguments.is_empty() {
        true => None,
        false => Some(renamed(mode, arguments)?),
    };
    let mut object: ItemImpl = syn::parse2(input)?;
    let class = class_of(mode, &object)?;
    let mut errors: Vec<Error> = Vec::new();
    let (mut calls, mut jobs) = (Vec::new(), Vec::new());
    let mut kept = Vec::new();
    for item in std::mem::take(&mut object.items) {
        match item {
            ImplItem::Fn(mut method) => match marked(&mut method.attrs) {
                Ok(None) => kept.push(ImplItem::Fn(method)),
                Ok(Some(kind)) => match (kind, call(mode, kind, method)) {
                    (Kind::Call, Ok(call)) => calls.push(call),
                    (Kind::Job, Ok(job)) => jobs.push(job),
                    (_, Err(error)) => errors.push(error),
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
                    "{} goes on the `impl {} for {class}` block: put the calls there",
                    mode.attribute(),
                    mode.block()
                ),
            ),
        );
    } else if !object.generics.params.is_empty() {
        let message = match mode {
            Mode::Object => "a class with calls is not generic: give it a type of its own",
            Mode::Entrypoint => "an entrypoint is not generic: give it a type of its own",
        };
        errors.insert(0, Error::new_spanned(&object.generics, message));
    } else if calls.is_empty() && jobs.is_empty() && errors.is_empty() {
        errors.push(Error::new(
            Span::call_site(),
            match mode {
                Mode::Object => format!(
                    "#[durable::object] gives a class calls and jobs, and {class} has none: mark a method with #[call] or #[job], or remove the attribute"
                ),
                Mode::Entrypoint => format!(
                    "#[worker::entrypoint] gives an entrypoint calls, and {class} has none: mark a method with #[call]"
                ),
            },
        ));
    }
    for (kind, marked) in [(Kind::Call, &calls), (Kind::Job, &jobs)] {
        let Some(first) = marked.first() else {
            continue;
        };
        let vis = first.method.vis.to_token_stream().to_string();
        for call in &marked[1..] {
            if call.method.vis.to_token_stream().to_string() != vis {
                let shown = match &first.method.vis {
                    Visibility::Inherited => "no visibility".to_owned(),
                    vis => format!("`{}`", vis.to_token_stream()),
                };
                errors.push(Error::new_spanned(
                    &call.method.sig,
                    format!(
                        "the {}s of {} make one trait, so they share one visibility: write the same as on {}, {shown}, on {}",
                        kind.word(),
                        mode.noun(),
                        first.method.sig.ident,
                        call.method.sig.ident
                    ),
                ));
            }
        }
    }
    object.items = kept;
    let module = mode.module();
    let private = quote!(#module::__private);
    let fetches =
        (object.items.iter()).any(|item| matches!(item, ImplItem::Fn(f) if f.sig.ident == "fetch"));
    if matches!(mode, Mode::Object) && object.trait_.is_some() && !fetches {
        object.items.push(syn::parse_quote! {
            fn fetch(
                &self,
                _: &<Self as #module::Object>::Given,
                _: #private::Request,
            ) -> impl #private::Future<Output = #private::Result<#private::Response>> {
                async { Err(#private::no_fetch(<Self as #module::Object>::CLASS)) }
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
    if !jobs.is_empty() {
        let names = (jobs.iter()).map(|job| (job.method.sig.ident.to_string(), &job.shape));
        let names = names.map(|(name, shape)| quote!((#name, #shape)));
        object.items.push(syn::parse_quote! {
            #[doc(hidden)]
            const JOBS: &'static [(&'static str, &'static str)] = &[#(#names),*];
        });
        let dispatch = dispatch(mode, &private, &jobs);
        object.items.push(syn::parse_quote! {
            #[doc(hidden)]
            fn __job<'a>(
                &'a self,
                __given: &'a <Self as #module::Object>::Given,
                __name: &'a str,
                __arguments: &'a str,
            ) -> impl #private::Future<Output = #private::Outcome> + 'a {
                #dispatch
            }
        });
    }
    let handles = handles(&module, &private, &class, &jobs);
    let job_methods = jobs.iter().map(|job| &job.method);
    let Some(first) = calls.first() else {
        return Ok(quote! {
            #object
            impl #class {
                #(#job_methods)*
            }
            #handles
        });
    };
    let vis = first.method.vis.clone();
    let calls_trait = renamed.unwrap_or_else(|| format_ident!("{class}Calls"));
    let names: Vec<String> = (calls.iter())
        .map(|call| call.method.sig.ident.to_string())
        .collect();
    object.items.push(syn::parse_quote! {
        #[doc(hidden)]
        const CALLS: &'static [&'static str] = &[#(#names),*];
    });
    let dispatch = dispatch(mode, &private, &calls);
    object.items.push(match mode {
        Mode::Object => syn::parse_quote! {
            #[doc(hidden)]
            fn __call<'a>(
                &'a self,
                __given: &'a <Self as #module::Object>::Given,
                __name: &'a str,
                __arguments: &'a str,
            ) -> impl #private::Future<Output = #private::Outcome> + 'a {
                #dispatch
            }
        },
        Mode::Entrypoint => syn::parse_quote! {
            #[doc(hidden)]
            fn __call<'a>(
                __given: &'a <Self as #module::Entrypoint>::Given,
                __name: &'a str,
                __arguments: &'a str,
            ) -> impl #private::Future<Output = #private::Outcome> + 'a {
                #dispatch
            }
        },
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
            let shape = &call.shape;
            quote!(#signature { #private::call(self, #name, #shape, (#(#bound,)*)) })
        });
    let methods = calls.iter().map(|call| &call.method);
    let (doc, made) = match mode {
        Mode::Object => (
            format!(" The calls of the Durable Object class [`{class}`], made through a stub."),
            quote! {
                impl #calls_trait for #module::Stub<#class> {
                    #(#made)*
                }
            },
        ),
        Mode::Entrypoint => (
            format!(" The calls of the Worker entrypoint [`{class}`], made through a binding."),
            quote! {
                impl<__Host> #calls_trait for #module::Calls<#class, __Host> {
                    #(#made)*
                }
            },
        ),
    };
    Ok(quote! {
        #object
        impl #class {
            #(#methods)*
            #(#job_methods)*
        }
        #handles
        #[doc = #doc]
        #vis trait #calls_trait {
            #(#declared)*
        }
        #made
    })
}

fn dispatch(mode: Mode, private: &TokenStream2, calls: &[Call]) -> TokenStream2 {
    let arms = calls.iter().map(|call| {
        let method = &call.method.sig.ident;
        let name = method.to_string();
        let (bound, types): (Vec<_>, Vec<_>) = call.arguments.iter().cloned().unzip();
        let shape = &call.shape;
        let read = quote_spanned! {call.method.sig.inputs.span()=>
            #private::arguments::<(#(#types,)*)>(__arguments, #shape)
        };
        let answered = match mode {
            Mode::Object => quote_spanned! {call.answer.span()=>
                #private::answer(self.#method(__given, #(#bound),*).await)
            },
            Mode::Entrypoint => quote_spanned! {call.answer.span()=>
                #private::answer(Self::#method(__given, #(#bound),*).await)
            },
        };
        quote! {
            #name => match #read {
                Ok((#(#bound,)*)) => #answered,
                Err(__unread) => __unread,
            },
        }
    });
    quote! {
        async move {
            match __name {
                #(#arms)*
                _ => #private::Outcome::Unknown,
            }
        }
    }
}

fn handles(
    module: &TokenStream2,
    private: &TokenStream2,
    class: &Ident,
    jobs: &[Call],
) -> TokenStream2 {
    let Some(first) = jobs.first() else {
        return TokenStream2::new();
    };
    let vis = &first.method.vis;
    let jobs_trait = format_ident!("{class}Jobs");
    let (mut declared, mut made, mut handles) = (Vec::new(), Vec::new(), Vec::new());
    for job in jobs {
        let method = &job.method.sig.ident;
        let (name, shape) = (method.to_string(), &job.shape);
        let words = name.trim_start_matches("r#").split('_');
        let words = words.map(|word| {
            let mut letters = word.chars();
            let first = letters
                .next()
                .map(|letter| letter.to_uppercase().to_string());
            first.unwrap_or_default() + letters.as_str()
        });
        let handle = format_ident!(
            "{class}{}Job",
            words.collect::<String>(),
            span = method.span()
        );
        let docs: Vec<_> = (job.method.attrs.iter())
            .filter(|attr| attr.path().is_ident("doc"))
            .collect();
        let (bound, types): (Vec<_>, Vec<_>) = job.arguments.iter().cloned().unzip();
        let when = |name| Ident::new(name, Span::mixed_site());
        let (time, delay) = (when("time"), when("delay"));
        let (pause, cron) = (when("pause"), when("cron"));
        declared.push(quote!(#(#docs)* fn #method(&self, id: impl Into<String>) -> #handle;));
        made.push(quote! {
            fn #method(&self, id: impl Into<String>) -> #handle {
                #handle(self.__job(#name, #shape, id))
            }
        });
        let doc = format!(" The job [`{class}::{name}`] of one ID.");
        handles.push(quote! {
            #[doc = #doc]
            #[must_use = "say when it runs, or cancel it"]
            #vis struct #handle(#private::Job);

            #[allow(dead_code)]
            impl #handle {
                /// Run it at this time, or at once when that is over, in place of
                /// one scheduled before.
                #vis fn at(self, #time: #private::SystemTime, #(#bound: #types),*) -> #private::Result<()> {
                    self.0.at(#time, (#(#bound,)*))
                }

                /// Run it after this time, in place of one scheduled before.
                #vis fn after(self, #delay: #private::Duration, #(#bound: #types),*) -> #private::Result<()> {
                    self.0.after(#delay, (#(#bound,)*))
                }

                /// Run it again and again with this pause, first after one, until it
                /// is cancelled. Saying the same again changes nothing.
                #vis fn every(self, #pause: #private::Duration, #(#bound: #types),*) -> #private::Result<()> {
                    self.0.every(#pause, (#(#bound,)*))
                }

                /// Run it whenever this says, such as `cron!("0 9 * * MON-FRI")`, until
                /// it is cancelled. Saying the same again changes nothing.
                #vis fn cron(self, #cron: impl Into<::spelter_cloudflare::cron::ZonedCron>, #(#bound: #types),*) -> #private::Result<()> {
                    self.0.cron(#cron.into(), (#(#bound,)*))
                }

                /// Forget it. One that runs already is not stopped. `false` when
                /// there is none.
                #vis fn cancel(self) -> #private::Result<bool> {
                    self.0.cancel()
                }

                /// What the object keeps of it, if any.
                #vis fn stored(self) -> #private::Result<Option<#module::Stored>> {
                    self.0.stored()
                }
            }
        });
    }
    let doc =
        format!(" The jobs of the Durable Object class [`{class}`], in `state.jobs::<{class}>()`.");
    quote! {
        #[doc = #doc]
        #vis trait #jobs_trait {
            #(#declared)*
        }
        impl #jobs_trait for #module::Jobs<#class> {
            #(#made)*
        }
        #(#handles)*
    }
}

fn renamed(mode: Mode, arguments: TokenStream2) -> syn::Result<Ident> {
    let parser = |input: syn::parse::ParseStream| {
        let key = Ident::parse_any(input)?;
        if key != "calls" {
            let message = match mode {
                Mode::Object => {
                    "#[durable::object] takes only the name of its calls trait: write #[durable::object(calls = RoomApi)]"
                }
                Mode::Entrypoint => {
                    "#[worker::entrypoint] takes only the name of its calls trait: write #[worker::entrypoint(calls = AccountsApi)]"
                }
            };
            return Err(Error::new(key.span(), message));
        }
        input.parse::<Token![=]>()?;
        input.parse::<Ident>()
    };
    syn::parse::Parser::parse2(parser, arguments)
}

fn class_of(mode: Mode, object: &ItemImpl) -> syn::Result<Ident> {
    if let Type::Path(path) = &*object.self_ty
        && path.qself.is_none()
        && let Some(last) = path.path.segments.last()
        && last.arguments.is_empty()
    {
        return Ok(last.ident.clone());
    }
    let message = match mode {
        Mode::Object => "a class with calls is a type named by a path: give it a type of its own",
        Mode::Entrypoint => "an entrypoint is a type named by a path: give it a type of its own",
    };
    Err(Error::new_spanned(&object.self_ty, message))
}

fn marked(attrs: &mut Vec<Attribute>) -> syn::Result<Option<Kind>> {
    let kind = |attr: &Attribute| {
        let kinds = [Kind::Call, Kind::Job];
        kinds
            .into_iter()
            .find(|kind| attr.path().is_ident(kind.word()))
    };
    let Some(index) = attrs.iter().position(|attr| kind(attr).is_some()) else {
        return Ok(None);
    };
    let attr = attrs.remove(index);
    let found = kind(&attr);
    let word = found.map_or("", Kind::word);
    if !matches!(attr.meta, syn::Meta::Path(_)) {
        return Err(Error::new_spanned(
            attr,
            format!("#[{word}] takes nothing: write #[{word}]"),
        ));
    }
    if let Some(other) = attrs.iter().find(|attr| kind(attr).is_some()) {
        return Err(Error::new_spanned(
            other,
            "a method is a call or a job: let one that others call schedule a job of its own",
        ));
    }
    Ok(found)
}

fn call(mode: Mode, kind: Kind, method: ImplItemFn) -> syn::Result<Call> {
    let word = kind.word();
    let sig = &method.sig;
    let name = &sig.ident;
    let at = |message: String| Err(Error::new_spanned(sig, message));
    if sig.asyncness.is_none() {
        return at(format!(
            "the {word} {name} is not async: write `{} -> Result<T>`",
            mode.given(name)
        ));
    }
    if !sig.generics.params.is_empty() || sig.generics.where_clause.is_some() {
        return at(format!(
            "the {word} {name} is generic: give its arguments and its answer concrete types"
        ));
    }
    if matches!((mode, kind), (Mode::Entrypoint, Kind::Job)) {
        return at(format!(
            "the job {name} has no object to keep it: an entrypoint keeps nothing between calls"
        ));
    }
    if kind == Kind::Job && name == "all" {
        return at(
            "the jobs of an object already have `all`: give the job another name".to_owned(),
        );
    }
    if matches!((mode, kind), (Mode::Object, Kind::Call)) && (name == "fetch" || name == "id") {
        return at(format!(
            "a stub already has `{name}`: give the call another name"
        ));
    }
    let mut inputs = sig.inputs.iter().peekable();
    let by_reference = |input: Option<&FnArg>| {
        matches!(input, Some(FnArg::Receiver(r))
            if r.mutability.is_none() && matches!(r.kind, ReceiverKind::Reference(_, _, None)))
    };
    match mode {
        Mode::Object if !by_reference(inputs.next()) => {
            return at(format!(
                "the {word} {name} takes `&self` first: write `{}`",
                mode.given(name)
            ));
        }
        Mode::Entrypoint if matches!(inputs.peek(), Some(FnArg::Receiver(_))) => {
            return at(format!(
                "the {word} {name} of an entrypoint takes no `self`, since an entrypoint keeps nothing between calls: write `{}`",
                mode.given(name)
            ));
        }
        _ => {}
    }
    let given = matches!(inputs.next(), Some(FnArg::Typed(t))
        if matches!(&*t.ty, Type::Reference(r) if r.mutability.is_none()));
    if !given {
        let (whose, when) = match mode {
            Mode::Object => ("class", "second"),
            Mode::Entrypoint => ("Worker", "first"),
        };
        return at(format!(
            "the {word} {name} takes what its {whose} is given {when}: write `{}`",
            mode.given(name)
        ));
    }
    let mut arguments = Vec::new();
    let mut shown_arguments = Vec::new();
    for (index, input) in inputs.enumerate() {
        let FnArg::Typed(typed) = input else {
            unreachable!("a receiver comes first");
        };
        let bound = match &*typed.pat {
            Pat::Ident(pat) if pat.by_ref.is_none() && pat.subpat.is_none() => pat.ident.clone(),
            _ => format_ident!("__argument{index}"),
        };
        if borrowed(&typed.ty) {
            let argument = match &*typed.pat {
                Pat::Ident(pat) => pat.ident.to_string(),
                _ => format!("in position {}", index + 1),
            };
            return at(format!(
                "the argument {argument} of the {word} {name} is borrowed, and a {word}'s arguments travel as values: write an owned type, such as String for &str"
            ));
        }
        let label = match &*typed.pat {
            Pat::Ident(pat) => pat.ident.to_string(),
            _ => "_".to_owned(),
        };
        shown_arguments.push(format!("{label}: {}", shown(&typed.ty)));
        arguments.push((bound, (*typed.ty).clone()));
    }
    let answer = match &sig.output {
        ReturnType::Default => {
            return at(format!(
                "the {word} {name} answers nothing: write `-> Result<()>`, or what it answers"
            ));
        }
        ReturnType::Type(_, ty) => match answered(ty) {
            Some(answer) => answer,
            None => {
                return at(format!(
                    "the {word} {name} answers a value, not a Result: write `-> Result<{}>`",
                    shown(ty)
                ));
            }
        },
    };
    if borrowed(&answer) {
        return at(format!(
            "the {word} {name} answers a borrowed value, and an answer travels as a value: write an owned type, such as String for &str"
        ));
    }
    let shape = format!("{name}({})", shown_arguments.join(", "));
    let shape = match kind {
        Kind::Call => format!("{shape} -> {}", shown(&answer)),
        Kind::Job if matches!(&answer, Type::Tuple(none) if none.elems.is_empty()) => shape,
        Kind::Job => {
            return at(format!(
                "the job {name} answers {}, and nobody waits for a job: write `-> Result<()>`",
                shown(&answer)
            ));
        }
    };
    Ok(Call {
        method,
        arguments,
        answer,
        shape,
    })
}

fn shown(ty: &Type) -> String {
    let text = ty.to_token_stream().to_string();
    let mut text = text.split_whitespace().collect::<Vec<_>>().join(" ");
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

    fn expanded(mode: Mode, arguments: &str, input: &str) -> syn::File {
        let arguments = TokenStream2::from_str(arguments).unwrap();
        let Ok(output) = expand(mode, arguments, TokenStream2::from_str(input).unwrap()) else {
            panic!("refused");
        };
        syn::parse2(output).unwrap()
    }

    fn refused_as(mode: Mode, arguments: &str, input: &str) -> (String, usize) {
        let arguments = TokenStream2::from_str(arguments).unwrap();
        let input = TokenStream2::from_str(input).unwrap();
        let Err(refused) = expand(mode, arguments, input) else {
            panic!("expanded");
        };
        let error = refused.error;
        (error.to_string(), error.span().start().line)
    }

    fn refused(input: &str) -> (String, usize) {
        refused_as(Mode::Object, "", input)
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

    const ERRANDS: &str = r#"
impl durable::Object for Errands {
    const CLASS: &'static str = "Errands";
    type Given = ();

    async fn start(state: State, _: &()) -> Result<Self> {
        Ok(Errands(state))
    }

    #[job]
    async fn give_up(&self, _: &(), seat: u32) -> Result<()> {
        Ok(())
    }
}
"#;

    #[test]
    fn a_class_can_have_jobs_and_no_calls() {
        let file = expanded(Mode::Object, "", ERRANDS);
        let [
            syn::Item::Impl(object),
            syn::Item::Impl(methods),
            syn::Item::Trait(jobs),
            syn::Item::Impl(on_jobs),
            syn::Item::Struct(handle),
            syn::Item::Impl(on_handle),
        ] = &file.items[..]
        else {
            panic!("{}", file.items.len());
        };
        assert_eq!(
            names(&object.items),
            ["CLASS", "Given", "start", "fetch", "JOBS", "__job"]
        );
        assert_eq!(names(&methods.items), ["give_up"]);
        assert_eq!(jobs.ident, "ErrandsJobs");
        assert_eq!(names(&on_jobs.items), ["give_up"]);
        assert_eq!(handle.ident, "ErrandsGiveUpJob");
        let kept = ["at", "after", "every", "cron", "cancel", "stored"];
        assert_eq!(names(&on_handle.items), kept);
        let shape = object.to_token_stream().to_string();
        assert!(
            shape.contains("(\"give_up\" , \"give_up(seat: u32)\")"),
            "{shape}"
        );
    }

    #[test]
    fn a_job_answers_nobody_and_an_entrypoint_has_none() {
        let answers = ERRANDS.replace("seat: u32) -> Result<()>", "seat: u32) -> Result<u32>");
        assert_eq!(
            refused(&answers).0,
            "the job give_up answers u32, and nobody waits for a job: write `-> Result<()>`"
        );
        let both = ERRANDS.replace("#[job]", "#[job]\n    #[call]");
        assert_eq!(
            refused(&both).0,
            "a method is a call or a job: let one that others call schedule a job of its own"
        );
        let entrypoint = refused_as(Mode::Entrypoint, "", ERRANDS).0;
        assert_eq!(
            entrypoint,
            "the job give_up has no object to keep it: an entrypoint keeps nothing between calls"
        );
    }

    #[test]
    fn calls_move_to_the_class_and_get_a_dispatcher_and_a_trait_on_the_stub() {
        let file = expanded(Mode::Object, "", ROOM);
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
        let [syn::Item::Impl(object), ..] = &expanded(Mode::Object, "", &fetching).items[..] else {
            panic!("no impl");
        };
        assert_eq!(
            names(&object.items),
            ["CLASS", "Given", "start", "fetch", "CALLS", "__call"]
        );
        let renamed = expanded(Mode::Object, "calls = RoomApi", ROOM);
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
        let Err(refused) = expand(
            Mode::Object,
            TokenStream2::new(),
            TokenStream2::from_str(&input).unwrap(),
        ) else {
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
            "#[durable::object] gives a class calls and jobs, and Room has none: mark a method with #[call] or #[job], or remove the attribute"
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

    const ACCOUNTS: &str = r#"
impl worker::Entrypoint for Accounts {
    const NAME: &'static str = "Accounts";
    type Given = ApiDeps;

    /// Find an account.
    #[call]
    pub async fn find(given: &ApiDeps, id: u64) -> Result<Account> {
        todo!()
    }

    #[call]
    pub async fn open(_: &ApiDeps, name: String, mut balance: Option<u64>) -> spelter::Result<u64> {
        Ok(1)
    }
}
"#;

    #[test]
    fn entrypoint_calls_move_to_the_type_and_get_a_dispatcher_and_a_trait_on_the_binding() {
        let file = expanded(Mode::Entrypoint, "", ACCOUNTS);
        let [
            syn::Item::Impl(entrypoint),
            syn::Item::Impl(inherent),
            syn::Item::Trait(calls),
            syn::Item::Impl(binding),
        ] = &file.items[..]
        else {
            panic!("{} items", file.items.len());
        };
        assert!(entrypoint.trait_.is_some());
        assert_eq!(
            names(&entrypoint.items),
            ["NAME", "Given", "CALLS", "__call"]
        );
        let syn::ImplItem::Fn(dispatch) = &entrypoint.items[3] else {
            panic!()
        };
        assert!(!matches!(
            dispatch.sig.inputs.first(),
            Some(syn::FnArg::Receiver(_))
        ));
        assert!(inherent.trait_.is_none());
        assert_eq!(names(&inherent.items), ["find", "open"]);
        let syn::ImplItem::Fn(find) = &inherent.items[0] else {
            panic!()
        };
        assert!(find.attrs.iter().all(|a| !a.path().is_ident("call")));
        assert!(find.attrs.iter().any(|a| a.path().is_ident("doc")));
        assert_eq!(calls.ident, "AccountsCalls");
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
                "& self , id : u64",
                "& self , name : String , balance : Option < u64 >"
            ]
        );
        let path = &binding.self_ty;
        assert_eq!(
            quote::quote!(#path).to_string(),
            ":: spelter_cloudflare :: worker :: Calls < Accounts , __Host >"
        );
        let renamed = expanded(Mode::Entrypoint, "calls = AccountsApi", ACCOUNTS);
        assert!(matches!(&renamed.items[2], syn::Item::Trait(t) if t.ident == "AccountsApi"));
    }
}
