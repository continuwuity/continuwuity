use proc_macro2::TokenStream;
use quote::quote;
use syn::{Data, DeriveInput, Error, Fields, spanned::Spanned};

use crate::Result;

pub(crate) fn derive(input: &DeriveInput) -> Result<TokenStream> {
	let ident = &input.ident;
	let Data::Struct(data) = &input.data else {
		return Err(Error::new(input.span(), "FromDeps can only be derived for structs"));
	};
	let Fields::Named(fields) = &data.fields else {
		return Err(Error::new(
			data.fields.span(),
			"FromDeps requires a struct with named fields",
		));
	};

	let mut inits = Vec::with_capacity(fields.named.len());
	for field in &fields.named {
		let field_ident = field
			.ident
			.as_ref()
			.ok_or_else(|| Error::new(field.span(), "expected named field"))?;

		let mut is_default = false;
		for attr in &field.attrs {
			if attr.path().is_ident("from_deps") {
				attr.parse_nested_meta(|meta| {
					if meta.path.is_ident("default") {
						is_default = true;
						Ok(())
					} else {
						Err(meta.error("expected `default`"))
					}
				})?;
			}
		}

		if is_default {
			inits.push(quote! { #field_ident: ::std::default::Default::default() });
		} else {
			inits.push(quote! { #field_ident: ctx.get() });
		}
	}

	Ok(quote! {
		impl crate::service::FromDeps for #ident {
			fn from_deps(ctx: &crate::service::BuildCtx) -> Self {
				Self {
					#(#inits,)*
				}
			}
		}
	})
}
