//! The provider clients and the Kyiv group lookup as the address service calls them.

use super::*;
use std::time::SystemTime;

/// `refs=lambda settlement, street: self.address_refs(source.id, settlement, street)`.
pub type RefsFn = Arc<dyn Fn(&str, &str) -> Result<Option<Vec<String>>, Error> + Send + Sync>;

/// The keyword arguments the service passes to `client.lookup(settlement, street, ...)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LookupOptions {
    /// `allow_proxy=False` is passed only when the proxy is forbidden.
    pub allow_proxy: bool,
    /// `buildings=[...]`: a targeted check of these houses only.
    pub buildings: Option<Vec<String>>,
}

/// `answer["fetched_at"]`: a datetime or the text a client gave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fetched {
    Time(jiff::Timestamp),
    Text(String),
}

/// The answer of `client.lookup(...)`: `raw`, `context`, `fetched_at`, `request_data` and
/// `invalid_json` (absent: false).
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub raw: PyValue,
    pub context: PyValue,
    /// `None`: absent or falsy (the service then reads its clock).
    pub fetched_at: Option<Fetched>,
    pub request_data: PyValue,
    pub invalid_json: bool,
}

/// A provider client (`DtekAddressClient` or a regional client).
pub trait AddressClient: Send + Sync {
    /// `await client.catalog()`.
    fn catalog(&self) -> BoxFuture<'_, Result<PyValue, Error>>;
    /// `await client.lookup(settlement, street, **options)`.
    fn lookup<'a>(
        &'a self,
        settlement: &'a str,
        street: &'a str,
        options: LookupOptions,
    ) -> BoxFuture<'a, Result<Answer, Error>>;
    /// `client.fresh_catalog` when it is a dict, set to `None` by reading it.
    fn take_fresh_catalog(&self) -> Option<PyValue> {
        None
    }
    /// `getattr(client, "using_proxy", False)`.
    fn using_proxy(&self) -> bool {
        false
    }
    /// `getattr(client, "targeted_lookup", False)`.
    fn targeted_lookup(&self) -> bool {
        false
    }
    /// `await client.aclose()`.
    fn aclose(&self) -> BoxFuture<'_, Result<(), Error>>;
    /// `client.settings = settings`, then `_apply_settings_to_fetcher(client._fetcher, ...)`
    /// where the client has a `_fetcher` (`SourceService.update_proxy`).
    fn set_settings(&self, _settings: Arc<Settings>) {}
    /// `client.settings` and `client._fetcher.settings`, those the client has.
    fn settings(&self) -> [Option<Arc<Settings>>; 2] {
        [None, None]
    }
}

/// `_client(source_id)` for a source without a client yet: `regional(settings, source.id,
/// refs=...)` or `DtekAddressClient(settings, parent.browsers)`.
pub trait ClientFactory: Send + Sync {
    fn create(
        &self,
        source: &Source,
        settings: &Settings,
        refs: RefsFn,
    ) -> Result<Arc<dyn AddressClient>, Error>;
}

/// A client the production factory built, by kind.
pub enum ProviderClient {
    Dtek(Arc<DtekClient>),
    Regional(Arc<regional_address_rs::port::api::RegionalAddressClient>),
}

pub type DtekClient =
    address_client_rs::port::api::DtekAddressClient<fetchers_rs::port::api::BrowserFetcher>;

/// The production [`ClientFactory`] (`_client`): `regional(settings, source.id, refs=...)` for
/// a regional source, else `DtekAddressClient(settings, parent.browsers)` (a context of its own
/// in the shared Chromium `browsers`), with `source.settings_for(settings)` checked against
/// `project_root`. The environments are the clients' seams (`Default`: the process's, with no
/// shared Chromium).
#[derive(Clone, Default)]
pub struct ProviderClients {
    pub browsers: Option<Arc<fetchers_rs::port::api::BrowserPool>>,
    pub project_root: std::path::PathBuf,
    pub fetch_env: fetchers_rs::port::api::FetchEnv,
    pub browser_env: fetchers_rs::port::api::BrowserEnv,
    pub address_env: address_client_rs::port::api::AddressEnv,
    pub regional_env: regional_address_rs::port::api::Env,
}

impl ProviderClients {
    /// The client of `source` with its kind.
    pub fn build(
        &self,
        source: &Source,
        settings: &Settings,
        refs: RefsFn,
    ) -> Result<ProviderClient, Error> {
        let checked = source.settings_for(settings, &self.project_root);
        let settings = Arc::new(checked.map_err(|e| Error::new("ValueError", e.0))?);
        let Some(provider) = AddressService::client_class(source) else {
            let (fetch, browser) = (self.fetch_env.clone(), self.browser_env.clone());
            let client = DtekClient::for_browser(
                settings,
                self.browsers.clone(),
                fetch,
                browser,
                self.address_env.clone(),
            );
            return Ok(ProviderClient::Dtek(Arc::new(client)));
        };
        let refs: regional_address_rs::port::api::RefsFn =
            Arc::new(move |settlement: &str, street: &str| {
                refs(settlement, street)
                    .map_err(|e| proxy_rs::port::api::ProxyError::new(e.class, e.message))
            });
        let client = regional_address_rs::port::api::RegionalAddressClient::new(
            provider,
            settings,
            &source.id,
            Some(refs),
            None,
            self.regional_env.clone(),
        );
        Ok(ProviderClient::Regional(Arc::new(client)))
    }
}

impl ClientFactory for ProviderClients {
    fn create(
        &self,
        source: &Source,
        settings: &Settings,
        refs: RefsFn,
    ) -> Result<Arc<dyn AddressClient>, Error> {
        Ok(match self.build(source, settings, refs)? {
            ProviderClient::Dtek(client) => client,
            ProviderClient::Regional(client) => client,
        })
    }
}

/// `await self.group_lookup.resolve(*key)` (its result is not used).
pub trait GroupResolver: Send + Sync {
    fn resolve<'a>(&'a self, key: &'a [String; 4]) -> BoxFuture<'a, Result<(), Error>>;
}

impl<H: group_lookup_rs::port::api::LookupHttp + Send + Sync> GroupResolver
    for group_lookup_rs::port::api::KyivGroupLookup<H>
{
    fn resolve<'a>(&'a self, key: &'a [String; 4]) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let options = group_lookup_rs::port::api::ResolveOptions::default();
            match group_lookup_rs::port::api::KyivGroupLookup::resolve(self, key, options).await {
                Ok(_) => Ok(()),
                Err(e) => Err(Error::new(class_name(e.class()), e.message())),
            }
        })
    }
}

/// An error class of another crate as a `&'static str` (each distinct name kept once).
pub fn class_name(class: &str) -> &'static str {
    static NAMES: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
    let mut names = lock(&NAMES);
    if let Some(found) = names.iter().find(|n| **n == class) {
        return found;
    }
    let leaked: &'static str = Box::leak(class.to_string().into_boxed_str());
    names.push(leaked);
    leaked
}

fn proxy_error(e: proxy_rs::port::api::ProxyError) -> Error {
    let mut error = Error::new(class_name(&e.class), e.message);
    if matches!(e.status_code, Some(403 | 429)) {
        error.kind = Some("http_refusal");
    }
    error
}

fn timestamp(at: SystemTime) -> jiff::Timestamp {
    jiff::Timestamp::try_from(at).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
}

impl AddressClient for regional_address_rs::port::api::RegionalAddressClient {
    fn catalog(&self) -> BoxFuture<'_, Result<PyValue, Error>> {
        Box::pin(async move { Self::catalog(self).await.map_err(proxy_error) })
    }

    fn lookup<'a>(
        &'a self,
        settlement: &'a str,
        street: &'a str,
        options: LookupOptions,
    ) -> BoxFuture<'a, Result<Answer, Error>> {
        Box::pin(async move {
            let options = regional_address_rs::port::api::LookupOptions {
                allow_proxy: options.allow_proxy,
                buildings: options
                    .buildings
                    .map(|b| b.into_iter().map(PyValue::Str).collect()),
            };
            let found = Self::lookup(self, settlement, street, options)
                .await
                .map_err(proxy_error)?;
            Ok(Answer {
                raw: found.raw,
                context: found.context,
                fetched_at: Some(Fetched::Time(found.fetched_at)),
                request_data: found.request_data,
                invalid_json: false,
            })
        })
    }

    fn take_fresh_catalog(&self) -> Option<PyValue> {
        match self.fresh_catalog() {
            Ok(Some(found @ PyValue::Dict(_))) => {
                self.set_fresh_catalog(None);
                Some(found)
            }
            _ => None,
        }
    }

    fn using_proxy(&self) -> bool {
        Self::using_proxy(self)
    }

    fn targeted_lookup(&self) -> bool {
        self.provider.targeted_lookup()
    }

    fn set_settings(&self, settings: Arc<Settings>) {
        self.settings.set(settings);
    }

    fn settings(&self) -> [Option<Arc<Settings>>; 2] {
        [Some(self.settings.get()), None]
    }

    fn aclose(&self) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            Self::aclose(self).await;
            Ok(())
        })
    }
}

impl<F> AddressClient for address_client_rs::port::api::DtekAddressClient<F>
where
    F: address_client_rs::port::api::AddressFetcher,
    for<'g> F::Guard<'g>: Sync,
{
    fn catalog(&self) -> BoxFuture<'_, Result<PyValue, Error>> {
        Box::pin(async move { Self::catalog(self).await.map_err(proxy_error) })
    }

    fn lookup<'a>(
        &'a self,
        settlement: &'a str,
        street: &'a str,
        options: LookupOptions,
    ) -> BoxFuture<'a, Result<Answer, Error>> {
        Box::pin(async move {
            if options.buildings.is_some() {
                return Err(Error::new(
                    "TypeError",
                    "DtekAddressClient.lookup() got an unexpected keyword argument 'buildings'",
                ));
            }
            let found = Self::lookup(self, settlement, street, None, options.allow_proxy)
                .await
                .map_err(proxy_error)?;
            let data = address_client_rs::port::api::request_data_value(&found.request_data);
            let request_data = py_value::bridge::from_bridge(&data).unwrap_or(PyValue::Null);
            Ok(Answer {
                raw: found.raw,
                context: found.context,
                fetched_at: Some(Fetched::Time(timestamp(found.fetched_at))),
                request_data,
                invalid_json: found.invalid_json,
            })
        })
    }

    fn using_proxy(&self) -> bool {
        Self::using_proxy(self)
    }

    fn aclose(&self) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { Self::aclose(self).await.map_err(proxy_error) })
    }

    fn set_settings(&self, settings: Arc<Settings>) {
        Self::set_settings(self, Arc::clone(&settings));
        self.fetcher().set_settings(settings);
    }

    fn settings(&self) -> [Option<Arc<Settings>>; 2] {
        [Some(Self::settings(self)), self.fetcher().settings()]
    }
}

#[cfg(test)]
mod refusal_tests {
    use super::*;

    #[test]
    fn classify_by_http_status_not_address_or_error_text() {
        for code in [None, Some(401), Some(403), Some(429), Some(503)] {
            let mut error = proxy_rs::port::api::ProxyError::new("FetchError", "403");
            error.status_code = code;
            assert_eq!(
                proxy_error(error).kind == Some("http_refusal"),
                matches!(code, Some(403 | 429))
            );
        }
    }
}
