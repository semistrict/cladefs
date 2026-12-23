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

/// What a field's serde attributes say of its layout.
#[derive(Default)]
struct FieldLayout {
    /// The module of its `#[serde(with = "module")]`, which fingerprints it.
    module: Option<Path>,
    /// Whether it is never serialized (`#[serde(skip)]`): no part of its type's layout.
    skipped: bool,
}

/// Reads the [`FieldLayout`] of a field with `attrs`, ignoring other serde attributes.
fn field_layout(attrs: &[Attribute]) -> syn::Result<FieldLayout> {
    let mut layout = FieldLayout::default();
    for attr in attrs {
        if !attr.path().is_ident("serde") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("with") {
                let lit: LitStr = meta.value()?.parse()?;
                layout.module = Some(lit.parse::<Path>()?);
            } else if meta.path.is_ident("skip") {
                layout.skipped = true;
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
    Ok(layout)
}

/// The fingerprint of `field`; none for one never serialized.
fn field_fingerprint(field: &Field) -> syn::Result<Option<TokenStream>> {
    let ty = &field.ty;
    let layout = field_layout(&field.attrs)?;
    Ok(match layout.module {
        _ if layout.skipped => None,
        Some(module) => Some(quote! { #module::fingerprint::<#ty>() }),
        None => Some(quote! { <#ty as ::formats::TypeFingerprint>::fingerprint() }),
    })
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
        Fields::Named(named) => named
            .named
            .iter()
            .filter_map(|field| {
                let name = field.ident.as_ref().map(Ident::to_string);
                Some(field_fingerprint(field).transpose()?.map(|expr| match name {
                    Some(name) => quote! { #name + ":" + &(#expr) },
                    None => quote! { &(#expr) },
                }))
            })
            .collect(),
        Fields::Unnamed(unnamed) => unnamed
            .unnamed
            .iter()
            .filter_map(|field| {
                Some(field_fingerprint(field).transpose()?.map(|expr| quote! { &(#expr) }))
            })
            .collect(),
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
