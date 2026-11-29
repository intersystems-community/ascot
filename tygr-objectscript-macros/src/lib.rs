//! The derives of the SQL grammar's two levels. `#[derive(Sugar)]` writes a type's core form beside it,
//! `NameCore`: the same type without the fields and variants marked `#[sugar]`, each kept field's type
//! `<Type as Sugar>::Core`. `#[derive(Desugar)]` writes the map from the type to that core, field by
//! field. A type whose conversion is written by hand, or an enum with a variant nothing of its own type
//! stands for, derives `Sugar` alone.
#![forbid(unsafe_code)]

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::punctuated::Punctuated;
use syn::{
    Attribute, Data, DeriveInput, Error, Fields, Generics, Ident, LitStr, Meta, Path, Token,
    Variant, parse_macro_input, parse_quote,
};

/// `Kw!("READ ONLY", "READONLY")`: a keyword, its words a blank apart and none the start of a longer
/// word, in its canonical spelling or others, a phrase one `Phrase` and the spellings one `Spellings`.
#[proc_macro]
#[allow(non_snake_case)]
pub fn Kw(input: TokenStream) -> TokenStream {
    let parser = Punctuated::<LitStr, Token![,]>::parse_terminated;
    let spellings = match syn::parse::Parser::parse(parser, input) {
        Ok(spellings) => spellings,
        Err(error) => return error.into_compile_error().into(),
    };
    let mut keywords = spellings.iter().map(keyword).rev();
    let last = keywords
        .next()
        .unwrap_or_else(|| quote!(::core::compile_error!("`Kw!` takes one spelling or more")));
    keywords
        .fold(
            last,
            |others, canonical| quote!(Spellings<#canonical, #others>),
        )
        .into()
}

/// `(StringEqCI!("READ"), NotFollowedBy<WordEnd>)`, a phrase's words a `Space1` apart in a `Phrase`.
fn keyword(spelling: &LitStr) -> TokenStream2 {
    let words: Vec<TokenStream2> = (spelling.value().split(' '))
        .map(|word| {
            let word = LitStr::new(word, spelling.span());
            quote!((StringEqCI!(#word), NotFollowedBy<WordEnd>))
        })
        .collect();
    match words.as_slice() {
        [word] => word.clone(),
        _ => {
            let parts = words.iter().enumerate().map(|(i, word)| match i {
                0 => word.clone(),
                _ => quote!(Space1, #word),
            });
            quote!(Phrase<(#(#parts),*)>)
        }
    }
}

/// `None`: unmarked; `Some(None)`: `#[sugar]`; `Some(Some(f))`: `#[sugar(f)]`.
fn mark(attrs: &[Attribute]) -> syn::Result<Option<Option<Path>>> {
    let Some(attr) = attrs.iter().find(|attr| attr.path().is_ident("sugar")) else {
        return Ok(None);
    };
    match &attr.meta {
        Meta::Path(_) => Ok(Some(None)),
        Meta::List(list) => Ok(Some(Some(list.parse_args()?))),
        Meta::NameValue(meta) => Err(Error::new_spanned(meta, "`#[sugar]` or `#[sugar(f)]`")),
    }
}

/// Whether the core keeps each field: every one but those marked `#[sugar]`.
fn kept(fields: &Fields) -> syn::Result<Vec<bool>> {
    (fields.iter())
        .map(|field| match mark(&field.attrs)? {
            None => Ok(true),
            Some(None) => Ok(false),
            Some(Some(f)) => Err(Error::new_spanned(f, "`#[sugar(f)]` goes on a variant")),
        })
        .collect()
}

/// Whether the core keeps the variant: unmarked, or converted by a hook over its dropped fields.
fn variant_kept(variant: &Variant) -> syn::Result<bool> {
    Ok(match mark(&variant.attrs)? {
        None => true,
        Some(None) => false,
        Some(Some(_)) => kept(&variant.fields)?.contains(&false),
    })
}

/// The generics with `bound` asked of each type parameter beside what the type asks.
fn bounded(generics: &Generics, bound: TokenStream2) -> Generics {
    let mut out = generics.clone();
    for param in out.type_params_mut() {
        param.bounds.push(parse_quote!(#bound));
    }
    out
}

fn tygr_attrs(attrs: &[Attribute]) -> impl Iterator<Item = &Attribute> {
    attrs.iter().filter(|attr| attr.path().is_ident("tygr"))
}

/// The kept fields, each type its core.
fn core_fields(fields: &Fields) -> syn::Result<TokenStream2> {
    let keep = kept(fields)?;
    let each = fields
        .iter()
        .zip(&keep)
        .filter(|(_, keep)| **keep)
        .map(|(field, _)| {
            let (vis, ty, tygr) = (&field.vis, &field.ty, tygr_attrs(&field.attrs));
            let ty = quote!(<#ty as crate::sql::desugar::Sugar>::Core);
            match &field.ident {
                Some(name) => quote!(#(#tygr)* #vis #name: #ty),
                None => quote!(#(#tygr)* #vis #ty),
            }
        });
    Ok(match fields {
        Fields::Named(_) => quote!({ #(#each,)* }),
        Fields::Unnamed(_) => quote!(( #(#each,)* )),
        Fields::Unit => quote!(),
    })
}

/// The core form of a type, `NameCore`, and `impl Sugar { type Core = NameCore }`; the core's rule in the
/// grammar keeps the type's name.
#[proc_macro_derive(Sugar, attributes(sugar))]
pub fn derive_sugar(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    sugar(&input)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn sugar(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let (vis, name) = (&input.vis, &input.ident);
    let core = format_ident!("{name}Core");
    let rule = name.to_string();
    let tygr = tygr_attrs(&input.attrs);
    let generics = bounded(&input.generics, quote!(crate::sql::desugar::Sugar));
    let (params, where_clause) = (&generics.params, &generics.where_clause);
    let item = match &input.data {
        Data::Struct(data) => {
            let fields = core_fields(&data.fields)?;
            match &data.fields {
                Fields::Named(_) => quote!(#vis struct #core<#params> #where_clause #fields),
                _ => quote!(#vis struct #core<#params> #fields #where_clause;),
            }
        }
        Data::Enum(data) => {
            let mut variants = Vec::new();
            for variant in &data.variants {
                if variant_kept(variant)? {
                    let (ident, tygr) = (&variant.ident, tygr_attrs(&variant.attrs));
                    let fields = core_fields(&variant.fields)?;
                    variants.push(quote!(#(#tygr)* #ident #fields));
                }
            }
            quote!(#vis enum #core<#params> #where_clause { #(#variants,)* })
        }
        Data::Union(_) => return Err(Error::new_spanned(name, "a struct or an enum")),
    };
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    Ok(quote! {
        #[derive(::tygr::Grammar)]
        #[tygr(name = #rule)]
        #(#tygr)*
        #item
        impl #impl_generics crate::sql::desugar::Sugar for #name #ty_generics #where_clause {
            type Core = #core #ty_generics;
        }
    })
}

/// The pattern binding the kept fields, and the dropped ones when `hook` takes them, those fields'
/// bindings, and the core's fields converted.
fn arm_parts(fields: &Fields, hook: bool) -> syn::Result<(TokenStream2, Vec<Ident>, TokenStream2)> {
    let keep = kept(fields)?;
    let names: Vec<Ident> = (fields.iter().enumerate())
        .map(|(i, field)| {
            field
                .ident
                .clone()
                .unwrap_or_else(|| format_ident!("__f{i}"))
        })
        .collect();
    let dropped = (names.iter().zip(&keep))
        .filter(|(_, keep)| !**keep)
        .map(|(name, _)| name.clone())
        .collect();
    let binds = names.iter().zip(&keep).map(|(name, keep)| match fields {
        _ if *keep || hook => quote!(#name),
        Fields::Named(_) => quote!(#name: _),
        _ => quote!(_),
    });
    let desugar = quote!(crate::sql::desugar::Desugar::desugar);
    let converted = (names.iter().zip(&keep))
        .filter(|(_, keep)| **keep)
        .map(|(name, _)| match fields {
            Fields::Named(_) => quote!(#name: #desugar(#name)),
            _ => quote!(#desugar(#name)),
        });
    Ok(match fields {
        Fields::Named(_) => (
            quote!({ #(#binds,)* }),
            dropped,
            quote!({ #(#converted,)* }),
        ),
        Fields::Unnamed(_) => (
            quote!(( #(#binds,)* )),
            dropped,
            quote!(( #(#converted,)* )),
        ),
        Fields::Unit => (quote!(), dropped, quote!()),
    })
}

/// The map to the core, field by field. `#[sugar(f)]` on a variant names its conversion: `f` takes the
/// variant's fields and gives the core type; when the variant has `#[sugar]` fields the core keeps it
/// without them, and `f` takes those fields and the converted variant.
#[proc_macro_derive(Desugar, attributes(sugar))]
pub fn derive_desugar(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    desugar(&input)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn desugar(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let name = &input.ident;
    let core = format_ident!("{name}Core");
    let body = match &input.data {
        Data::Struct(data) => {
            let (pattern, _, converted) = arm_parts(&data.fields, false)?;
            quote!(let Self #pattern = self; #core #converted)
        }
        Data::Enum(data) => {
            let mut arms = Vec::new();
            for variant in &data.variants {
                let ident = &variant.ident;
                let mark = mark(&variant.attrs)?;
                let hook = matches!(mark, Some(Some(_)));
                let (pattern, dropped, converted) = arm_parts(&variant.fields, hook)?;
                arms.push(match mark {
                    None => quote!(Self::#ident #pattern => #core::#ident #converted),
                    Some(Some(f)) if !dropped.is_empty() => {
                        quote!(Self::#ident #pattern => #f(#(#dropped,)* #core::#ident #converted))
                    }
                    Some(Some(f)) => {
                        let names = (variant.fields.iter().enumerate()).map(|(i, field)| {
                            field.ident.clone().unwrap_or_else(|| format_ident!("__f{i}"))
                        });
                        quote!(Self::#ident #pattern => #f(#(#names,)*))
                    }
                    Some(None) => {
                        let message = "nothing of this type stands for a `#[sugar]` variant: derive `Sugar` alone, and convert it in the type above";
                        return Err(Error::new_spanned(ident, message));
                    }
                });
            }
            quote!(match self { #(#arms,)* })
        }
        Data::Union(_) => return Err(Error::new_spanned(name, "a struct or an enum")),
    };
    // What the type asks of a parameter beyond `Grammar`, which a core is by `Sugar`, a conversion may
    // ask of the parameter's core: a blank's default.
    let mut generics = bounded(&input.generics, quote!(crate::sql::desugar::Desugar));
    let carried: Vec<TokenStream2> = (input.generics.type_params())
        .filter_map(|param| {
            let bounds: Vec<_> = (param.bounds.iter())
                .filter(|bound| !quote!(#bound).to_string().ends_with("Grammar"))
                .collect();
            let ident = &param.ident;
            (!bounds.is_empty())
                .then(|| quote!(<#ident as crate::sql::desugar::Sugar>::Core: #(#bounds)+*))
        })
        .collect();
    let where_clause = generics.make_where_clause();
    for predicate in carried {
        where_clause.predicates.push(parse_quote!(#predicate));
    }
    let (impl_generics, _, where_clause) = generics.split_for_impl();
    let (_, ty_generics, _) = input.generics.split_for_impl();
    Ok(quote! {
        impl #impl_generics crate::sql::desugar::Desugar for #name #ty_generics #where_clause {
            fn desugar(self) -> <Self as crate::sql::desugar::Sugar>::Core { #body }
        }
    })
}

/// `Clone`, for a generic type with a `Kw!` or `StringEq!` field, on which the built-in derive is refused.
#[proc_macro_derive(Cloned)]
pub fn derive_cloned(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    cloned(&input)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn cloned(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let name = &input.ident;
    let clone = quote!(::core::clone::Clone::clone);
    let fields = |path: TokenStream2, fields: &Fields| {
        let names: Vec<Ident> = (fields.iter().enumerate())
            .map(|(i, field)| {
                field
                    .ident
                    .clone()
                    .unwrap_or_else(|| format_ident!("__f{i}"))
            })
            .collect();
        match fields {
            Fields::Named(_) => {
                quote!(#path { #(#names,)* } => #path { #(#names: #clone(#names),)* })
            }
            Fields::Unnamed(_) => quote!(#path( #(#names,)* ) => #path( #(#clone(#names),)* )),
            Fields::Unit => quote!(#path => #path),
        }
    };
    let arms: Vec<TokenStream2> = match &input.data {
        Data::Struct(data) => vec![fields(quote!(Self), &data.fields)],
        Data::Enum(data) => (data.variants.iter())
            .map(|variant| {
                let ident = &variant.ident;
                fields(quote!(Self::#ident), &variant.fields)
            })
            .collect(),
        Data::Union(_) => return Err(Error::new_spanned(name, "a struct or an enum")),
    };
    let generics = bounded(&input.generics, quote!(::core::clone::Clone));
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    Ok(quote! {
        impl #impl_generics ::core::clone::Clone for #name #ty_generics #where_clause {
            fn clone(&self) -> Self {
                match self { #(#arms,)* }
            }
        }
    })
}
