// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Derive macro for [`formats::TypeFingerprint`], capturing the Serde-relevant field and variant
//! layout of frozen persistent types.

use proc_macro2::TokenStream;
use quote::quote;
use syn::{
    Attribute, Data, DataEnum, DataStruct, DeriveInput, Expr, Field, Fields, Ident, LitStr, Path,
    Token, parse_macro_input,
};

#[proc_macro_derive(TypeFingerprint, attributes(serde))]
pub fn derive_type_fingerprint(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    let expanded = match &input.data {
        Data::Struct(data) => derive_struct(&input.ident, data),
        Data::Enum(data) => derive_enum(&input.ident, data),
        Data::Union(_) => {
            Err(syn::Error::new_spanned(&input, "TypeFingerprint does not support unions"))
        }
    };
    match expanded {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

/// Extracts `module` from `#[serde(with = "module")]` and whether `#[serde(skip)]` is present.
fn serde_attrs(attrs: &[Attribute]) -> syn::Result<(Option<Path>, bool)> {
    let mut module = None;
    let mut skip = false;
    for attr in attrs {
        if !attr.path().is_ident("serde") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("with") {
                let lit: LitStr = meta.value()?.parse()?;
                module = Some(lit.parse::<Path>()?);
            } else if meta.path.is_ident("skip") {
                skip = true;
            } else if meta.input.peek(Token![=]) {
                let _: Expr = meta.value()?.parse()?;
            } else if meta.input.peek(syn::token::Paren) {
                let content;
                syn::parenthesized!(content in meta.input);
                let _: TokenStream = content.parse()?;
            }
            Ok(())
        })?;
    }
    Ok((module, skip))
}

fn field_fingerprint(field: &Field) -> syn::Result<Option<TokenStream>> {
    let (module, skip) = serde_attrs(&field.attrs)?;
    if skip {
        return Ok(None);
    }
    let ty = &field.ty;
    if let Some(module) = module {
        Ok(Some(quote! { #module::fingerprint::<#ty>() }))
    } else {
        Ok(Some(quote! { <#ty as ::formats::TypeFingerprint>::fingerprint() }))
    }
}

fn join_comma(parts: Vec<TokenStream>) -> TokenStream {
    let mut out = quote! { "" };
    for (idx, part) in parts.into_iter().enumerate() {
        if idx > 0 {
            out = quote! { #out + "," };
        }
        out = quote! { #out + #part };
    }
    out
}

fn encode_fields(fields: &Fields) -> syn::Result<Vec<TokenStream>> {
    match fields {
        Fields::Unit => Ok(Vec::new()),
        Fields::Named(named) => {
            let mut out = Vec::new();
            for field in &named.named {
                let Some(expr) = field_fingerprint(field)? else {
                    continue;
                };
                if let Some(ident) = &field.ident {
                    let name = ident.to_string();
                    out.push(quote! { #name + ":" + &(#expr) });
                } else {
                    out.push(quote! { &(#expr) });
                }
            }
            Ok(out)
        }
        Fields::Unnamed(unnamed) => {
            let mut out = Vec::new();
            for field in &unnamed.unnamed {
                let Some(expr) = field_fingerprint(field)? else {
                    continue;
                };
                out.push(quote! { &(#expr) });
            }
            Ok(out)
        }
    }
}

fn derive_struct(ident: &Ident, data: &DataStruct) -> syn::Result<TokenStream> {
    let body = join_comma(encode_fields(&data.fields)?);
    Ok(quote! {
        impl ::formats::TypeFingerprint for #ident {
            fn fingerprint() -> ::std::string::String {
                "struct {".to_owned() + #body + "}"
            }
        }
    })
}

fn derive_enum(ident: &Ident, data: &DataEnum) -> syn::Result<TokenStream> {
    let variants = data
        .variants
        .iter()
        .map(|variant| {
            let name = variant.ident.to_string();
            let fields = encode_fields(&variant.fields)?;
            if fields.is_empty() {
                Ok(quote! { #name })
            } else {
                let joined = join_comma(fields);
                Ok(quote! { #name + "(" + #joined + ")" })
            }
        })
        .collect::<syn::Result<Vec<_>>>()?;
    let body = join_comma(variants);
    Ok(quote! {
        impl ::formats::TypeFingerprint for #ident {
            fn fingerprint() -> ::std::string::String {
                "enum {".to_owned() + #body + "}"
            }
        }
    })
}
