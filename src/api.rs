use crate::schemas;
use futures::SinkExt as _;
use futures::StreamExt as _;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, Notify, watch};
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::Bytes;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const API_BASE: &str = "https://api.amc.husqvarna.dev/v1";
const TOKEN_URL: &str = "https://api.authentication.husqvarnagroup.dev/v1/oauth2/token";
const TOKEN_EXPIRATION_HEADROOM: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// Events from a mower that is believed to be disconnected cause the mower to be read, but not
/// more often than this.
const MIN_REQUESTED_MOWER_READ_GAP: Duration = Duration::from_secs(30);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);
/// The API requests of the last this long count against the budget.
const BUDGET_WINDOW: Duration = Duration::from_secs(3 * 60 * 60);
/// The API requests that each mower gets within `BUDGET_WINDOW`: twice what its periodic reads
/// make, a read of the mower and one of its work areas per poll.
const BUDGET_PER_MOWER: usize =
    2 * 2 * (BUDGET_WINDOW.as_secs() / POLL_INTERVAL.as_secs()) as usize;
/// Once over the budget, the periodic reads still go through, and one other request this often.
const OVER_BUDGET_GAP: Duration = Duration::from_secs(60);
/// Delays between the successive reads while somebody is waiting for a change to show up. Once these run out, the regular poll interval applies again.
const WAIT_POLL_DELAYS: [Duration; 5] = [
    Duration::from_secs(2),
    Duration::from_secs(3),
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(20),
];

/// What to read from the API, for the things that the websocket does not keep up to date.
#[derive(Clone, Copy, Default)]
pub(crate) struct Scope {
    pub(crate) work_areas: bool,
    /// The mower data other than the work areas.
    pub(crate) mower: bool,
}

impl Scope {
    const ALL: Scope = Scope {
        work_areas: true,
        mower: true,
    };

    fn union(self, other: Scope) -> Scope {
        Scope {
            work_areas: self.work_areas || other.work_areas,
            mower: self.mower || other.mower,
        }
    }
}

/// What an API request is for, as far as the budget is concerned.
#[derive(Clone, Copy, PartialEq)]
enum Traffic {
    /// The periodic reads, and the initial ones. These always go through.
    Poll,
    /// Everything else: commands, and the reads that events and commands ask for.
    Other,
}

/// Keeps a misbehaving controller, or a bug, from flooding the API.
#[derive(Default)]
struct Budget {
    /// When each request of the last `BUDGET_WINDOW` was made.
    recent: std::collections::VecDeque<tokio::time::Instant>,
    last_other: Option<tokio::time::Instant>,
    over: bool,
}

impl Budget {
    /// Count the request in, or refuse it.
    fn admit(&mut self, traffic: Traffic, mower_count: usize, request: &str) -> Result<(), Error> {
        let now = tokio::time::Instant::now();
        while self
            .recent
            .front()
            .is_some_and(|made| now.duration_since(*made) >= BUDGET_WINDOW)
        {
            self.recent.pop_front();
        }
        let limit = BUDGET_PER_MOWER * mower_count.max(1);
        let over = self.recent.len() >= limit;
        if over != self.over {
            self.over = over;
            match over {
                true => tracing::error!(limit, "too many API requests lately; will throttle"),
                false => tracing::info!("API requests are within the budget again"),
            }
        }
        if traffic == Traffic::Other {
            if over
                && self
                    .last_other
                    .is_some_and(|last| now.duration_since(last) < OVER_BUDGET_GAP)
            {
                return Err(Error::OverBudget(request.to_owned()));
            }
            self.last_other = Some(now);
        }
        self.recent.push_back(now);
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("could not get an access token")]
    GetToken(#[source] reqwest::Error),
    #[error("could not make a request to the `GET {1}` API endpoint")]
    Get(#[source] reqwest::Error, String),
    #[error("could not make a request to update the `{1}` API endpoint")]
    Write(#[source] reqwest::Error, String),
    #[error("API request to `{0}` was rejected with status {1}: {2}")]
    Rejected(String, reqwest::StatusCode, String),
    #[error("could not read the API response for `GET {1}`")]
    ReadGetResponse(#[source] reqwest::Error, String),
    #[error("could not read the API response for `{1}`")]
    ReadWriteResponse(#[source] reqwest::Error, String),
    #[error("an error in websocket")]
    Websocket(#[source] tungstenite::Error),
    #[error("not making the `{0}` API request: too many requests lately")]
    OverBudget(String),
}

impl Error {
    /// The API does not know the resource.
    pub(crate) fn is_not_found(&self) -> bool {
        matches!(self, Error::Rejected(_, status, _) if *status == reqwest::StatusCode::NOT_FOUND)
    }

    /// The API says that the cloud service has no connection to the mower.
    pub(crate) fn is_no_mower_connection(&self) -> bool {
        #[derive(serde::Deserialize)]
        struct Errors {
            errors: Vec<ErrorItem>,
        }
        #[derive(serde::Deserialize)]
        struct ErrorItem {
            code: String,
        }
        let Error::Rejected(_, _, body) = self else {
            return false;
        };
        self.is_not_found()
            && serde_json::from_str::<Errors>(body)
                .is_ok_and(|e| e.errors.iter().any(|e| e.code == "no.mower.connection"))
    }
}

struct Token {
    value: Arc<str>,
    expires_at: boot_time::Instant,
}

pub(crate) struct Client {
    http: reqwest::Client,
    app_key: String,
    app_secret: String,
    token: Mutex<Token>,
    mowers: Mutex<std::collections::BTreeMap<String, Arc<Mower>>>,
    initialized: watch::Sender<bool>,
    budget: std::sync::Mutex<Budget>,
}

impl Client {
    pub(crate) fn new(http: reqwest::Client, app_key: String, app_secret: String) -> Self {
        let (initialized, _) = watch::channel(false);
        Self {
            http,
            app_key,
            app_secret,
            token: Mutex::new(Token {
                value: Arc::from(""),
                expires_at: boot_time::Instant::now(),
            }),
            mowers: Mutex::new(std::collections::BTreeMap::new()),
            initialized,
            budget: Default::default(),
        }
    }

    pub(crate) async fn mowers(&self) -> Vec<Arc<Mower>> {
        self.mowers.lock().await.values().cloned().collect()
    }

    pub(crate) async fn wait_initialized(&self) {
        let mut initialized = self.initialized.subscribe();
        while !*initialized.borrow() {
            if initialized.changed().await.is_err() {
                return;
            }
        }
    }

    pub(crate) async fn run(self: Arc<Self>) -> Result<(), Error> {
        self.load_mowers().await?;
        let mowers = self.mowers().await;
        self.initialized.send_replace(true);
        for mower in mowers {
            let client = Arc::clone(&self);
            tokio::spawn(async move { client.refresh_loop(mower).await });
        }
        self.monitor_websocket().await
    }

    async fn load_mowers(&self) -> Result<(), Error> {
        let response = self
            .get::<schemas::automower::JsonApiDataListDocument>("/mowers", Traffic::Poll)
            .await?;
        for datum in response.data {
            if datum.r#type != "mower" {
                continue;
            }
            let mower = Arc::new(Mower::new(datum.id, datum.attributes));
            if let Err(error) = self.refresh(&mower, Scope::ALL, Traffic::Poll).await {
                tracing::warn!(%error, mower_id=%mower.id(), "could not load the mower data; keeping what the summary has");
            }
            self.mowers
                .lock()
                .await
                .insert(mower.id().to_owned(), mower);
        }
        Ok(())
    }

    async fn monitor_websocket(self: Arc<Self>) -> Result<(), Error> {
        'reconnect: loop {
            let token = self.token().await?;
            let mut request = "wss://ws.openapi.husqvarna.dev/v1"
                .into_client_request()
                .expect("valid websocket endpoint");
            let headers = request.headers_mut();
            headers.insert(
                "x-api-key",
                self.app_key.parse().expect("valid API key header"),
            );
            headers.insert(
                "authorization",
                format!("Bearer {token}")
                    .parse()
                    .expect("valid authorization header"),
            );
            headers.insert(
                "authorization-provider",
                "husqvarna".parse().expect("valid provider header"),
            );
            let (mut stream, response) = match tokio_tungstenite::connect_async(request).await {
                Ok(connection) => connection,
                Err(error) => {
                    tracing::warn!(%error, "could not connect to the Husqvarna websocket; retrying");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue 'reconnect;
                }
            };
            tracing::debug!(?response, "connected to Husqvarna websocket");
            let mut ping_timer = tokio::time::interval(Duration::from_secs(10));
            loop {
                tokio::select! {
                    result = stream.next() => {
                        let Some(result) = result else { continue 'reconnect; };
                        tracing::debug!(websocket_message=?result, "received a websocket message");
                        let message: Result<schemas::websocket::Event, _> = match result {
                            Ok(tungstenite::Message::Text(text)) => {
                                let event = serde_json::from_str(&text);
                                if event.is_err() && serde_json::from_str::<schemas::websocket::ConnectionEvent>(&text).is_ok() { continue; }
                                event
                            }
                            Ok(tungstenite::Message::Binary(bytes)) => serde_json::from_slice(&bytes),
                            Ok(tungstenite::Message::Ping(payload)) => { stream.feed(tungstenite::Message::Pong(payload)).await.expect("websocket pong send"); continue; }
                            Ok(tungstenite::Message::Pong(_)) => { tracing::debug!("got a pong"); continue; }
                            Ok(tungstenite::Message::Close(_)) | Err(tungstenite::Error::Protocol(_)) => continue 'reconnect,
                            Ok(tungstenite::Message::Frame(_)) => unreachable!(),
                            Err(error) => break 'reconnect Err(Error::Websocket(error)),
                        };
                        let event = match message {
                            Ok(event) => event,
                            Err(error) => { tracing::warn!(?error, "could not deserialize websocket message"); continue; }
                        };
                        let id = event_mower_id(&event);
                        let mower = self.mowers.lock().await.get(id).cloned();
                        if let Some(mower) = mower {
                            if mower.apply_event(&event).await {
                                mower.request_refresh(Scope {
                                    work_areas: true,
                                    ..Scope::default()
                                });
                            }
                        } else {
                            tracing::warn!(%id, "received event for an unknown mower");
                        }
                    }
                    _ = ping_timer.tick() => {
                        stream.feed(tungstenite::Message::Ping(Bytes::from_static(b"would be very nice of you to pong, thank you very much"))).await.expect("websocket ping send");
                    }
                }
            }
        }
    }

    /// Keeps the work areas and the rest of the mower data up to date, as the websocket does not
    /// tell about everything.
    ///
    /// Reads them periodically, whenever the mower asks for it, and at a quicker pace for as long
    /// as somebody is waiting for a change to show up (see `Mower::wait_for`). Reading the work
    /// areas and the stay-out zones postpones the next periodic read of those.
    async fn refresh_loop(self: Arc<Self>, mower: Arc<Mower>) {
        use tokio::time::Instant;
        let mut periodic = Instant::now();
        let mut quick: Option<Instant> = None;
        let mut quick_attempt = 0;
        let mut last_mower_read: Option<Instant> = None;
        loop {
            let wake = quick.map_or(periodic, |quick| quick.min(periodic));
            let mut scope = Scope::default();
            tokio::select! {
                _ = tokio::time::sleep_until(wake) => {}
                _ = mower.refresh_requested.notified() => {
                    scope = std::mem::take(&mut *mower.requested_scope.lock().unwrap());
                    // A disconnected mower can be sending events at any pace.
                    if scope.mower && last_mower_read.is_some_and(|read| read.elapsed() < MIN_REQUESTED_MOWER_READ_GAP) {
                        scope.mower = false;
                    }
                }
                _ = mower.waiters_changed.notified() => {
                    if mower.has_waiters() {
                        let soonest = Instant::now() + WAIT_POLL_DELAYS[0];
                        quick = Some(quick.map_or(soonest, |quick| quick.min(soonest)));
                        quick_attempt = 0;
                    } else {
                        quick = None;
                    }
                    continue;
                }
            }
            let now = Instant::now();
            let periodic_due = periodic <= now;
            if periodic_due {
                scope = Scope::ALL;
            }
            if quick.is_some_and(|quick| quick <= now) {
                scope = scope.union(mower.waiters_scope());
            }
            let traffic = match periodic_due {
                true => Traffic::Poll,
                false => Traffic::Other,
            };
            let result =
                tokio::time::timeout(REFRESH_TIMEOUT, self.refresh(&mower, scope, traffic)).await;
            match result {
                Ok(Ok(_)) => {}
                Ok(Err(error))
                    if error.is_no_mower_connection()
                        && !mower.snapshot().await.metadata.connected =>
                {
                    tracing::info!(%error, mower_id=%mower.id(), "could not refresh the data of a disconnected mower")
                }
                Ok(Err(error)) => {
                    tracing::warn!(%error, mower_id=%mower.id(), "could not refresh the mower data")
                }
                Err(_) => tracing::warn!(mower_id=%mower.id(), "mower data refresh timed out"),
            }
            let now = Instant::now();
            if scope.work_areas && scope.mower {
                periodic = now + POLL_INTERVAL;
            }
            if scope.mower {
                last_mower_read = Some(now);
            }
            mower.notify_waiters().await;
            quick = match WAIT_POLL_DELAYS.get(quick_attempt) {
                Some(delay) if mower.has_waiters() => {
                    quick_attempt += 1;
                    Some(now + *delay)
                }
                _ => None,
            };
        }
    }

    pub(crate) async fn post_mower(
        &self,
        mower_id: &str,
        command: &str,
        body: Option<serde_json::Value>,
    ) -> Result<(), Error> {
        let result = self
            .write(
                reqwest::Method::POST,
                Traffic::Other,
                &format!("/mowers/{mower_id}/{command}"),
                body,
            )
            .await;
        self.note_write_result(mower_id, result).await
    }

    pub(crate) async fn patch_mower(
        &self,
        mower_id: &str,
        path: &str,
        body: serde_json::Value,
    ) -> Result<(), Error> {
        let result = self
            .write(
                reqwest::Method::PATCH,
                Traffic::Other,
                &format!("/mowers/{mower_id}/{path}"),
                Some(body),
            )
            .await;
        self.note_write_result(mower_id, result).await
    }

    /// A write the API refused for the lack of a mower connection means that the mower is not
    /// connected, whatever the last read said, and a write it took means that the mower is. The
    /// next read has the final word.
    async fn note_write_result(
        &self,
        mower_id: &str,
        result: Result<(), Error>,
    ) -> Result<(), Error> {
        let connected = match &result {
            Ok(()) => true,
            Err(error) if error.is_no_mower_connection() => false,
            Err(_) => return result,
        };
        let mower = self.mowers.lock().await.get(mower_id).cloned();
        if let Some(mower) = mower
            && mower.set_connected(connected).await
        {
            match &result {
                // The first command to find out is a lost command. The ones after it are expected.
                Err(error) => {
                    tracing::error!(%error, %mower_id, "command refused: the mower is not connected")
                }
                Ok(()) => {
                    tracing::info!(%mower_id, "the API took a command for the mower; it is connected")
                }
            }
        }
        result
    }

    pub(crate) async fn token(&self) -> Result<Arc<str>, Error> {
        let now = boot_time::Instant::now();
        {
            let token = self.token.lock().await;
            if token.expires_at > now {
                return Ok(Arc::clone(&token.value));
            }
        }

        let response = self
            .http
            .post(TOKEN_URL)
            .header("accept", "application/json")
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", &self.app_key),
                ("client_secret", &self.app_secret),
            ])
            .send()
            .await
            .map_err(Error::GetToken)?
            .json::<schemas::oauth::TokenResponse>()
            .await
            .map_err(Error::GetToken)?;

        let mut token = self.token.lock().await;
        token.value = response.access_token.into();
        let duration =
            Duration::from_secs_f32(response.expires_in).saturating_sub(TOKEN_EXPIRATION_HEADROOM);
        token.expires_at = boot_time::Instant::now()
            .checked_add(duration)
            .expect("token expiry is within range");
        Ok(Arc::clone(&token.value))
    }

    /// Count the request against the budget, or refuse it.
    async fn admit(&self, traffic: Traffic, request: impl FnOnce() -> String) -> Result<(), Error> {
        let mower_count = self.mowers.lock().await.len();
        self.budget
            .lock()
            .unwrap()
            .admit(traffic, mower_count, &request())
    }

    async fn get<T>(&self, uri: &str, traffic: Traffic) -> Result<T, Error>
    where
        T: serde::de::DeserializeOwned,
    {
        self.admit(traffic, || format!("GET {uri}")).await?;
        let token = self.token().await?;
        tracing::debug!(%uri, method = "GET");
        let response = self
            .http
            .get(format!("{API_BASE}{uri}"))
            .header("accept", "application/vnd.api+json")
            .header("x-api-key", &self.app_key)
            .header("authorization", format!("Bearer {token}"))
            .header("authorization-provider", "husqvarna")
            .send()
            .await
            .map_err(|error| Error::Get(error, uri.to_owned()))?;
        let status = response.status();
        if !status.is_success() {
            let body = response
                .text()
                .await
                .map_err(|error| Error::ReadGetResponse(error, uri.to_owned()))?;
            return Err(Error::Rejected(format!("GET {uri}"), status, body));
        }
        tracing::debug!(?response, %uri, method = "GET");
        response
            .json::<T>()
            .await
            .map_err(|error| Error::ReadGetResponse(error, uri.to_owned()))
    }

    async fn write(
        &self,
        method: reqwest::Method,
        traffic: Traffic,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> Result<(), Error> {
        self.admit(traffic, || format!("{method} {uri}")).await?;
        let token = self.token().await?;
        let mut request = self
            .http
            .request(method.clone(), format!("{API_BASE}{uri}"))
            .header("accept", "application/vnd.api+json")
            .header("x-api-key", &self.app_key)
            .header("authorization", format!("Bearer {token}"))
            .header("authorization-provider", "husqvarna");
        if let Some(body) = &body {
            request = request
                .header("content-type", "application/vnd.api+json")
                .json(body);
        }
        let response = request
            .send()
            .await
            .map_err(|error| Error::Write(error, format!("{method} {uri}")))?;
        let status = response.status();
        if !status.is_success() {
            let body = response
                .text()
                .await
                .map_err(|error| Error::ReadWriteResponse(error, format!("{method} {uri}")))?;
            return Err(Error::Rejected(format!("{method} {uri}"), status, body));
        }
        let response = response
            .json::<serde_json::Value>()
            .await
            .map_err(|error| Error::ReadWriteResponse(error, format!("{method} {uri}")))?;
        tracing::debug!(?response, %uri, %method);
        Ok(())
    }

    /// Read what is in `scope` from the API.
    async fn refresh(&self, mower: &Mower, scope: Scope, traffic: Traffic) -> Result<(), Error> {
        let (work_areas, mower_state) = futures::join!(
            async {
                match scope.work_areas {
                    true => self.refresh_work_areas(mower, traffic).await,
                    false => Ok(()),
                }
            },
            async {
                match scope.mower {
                    true => self.refresh_mower(mower, traffic).await,
                    false => Ok(()),
                }
            },
        );
        // The API does not know the mower, e.g. because it was unenrolled. That is as good as
        // disconnected. A mower that is merely shut down is still read fine and says so itself.
        if mower_state
            .as_ref()
            .is_err_and(Error::is_no_mower_connection)
            && mower.set_connected(false).await
        {
            tracing::warn!(mower_id = %mower.id(), "the API has no connection to the mower");
        }
        work_areas.and(mower_state)
    }

    /// Read the current state of the mower, other than the work areas.
    async fn refresh_mower(&self, mower: &Mower, traffic: Traffic) -> Result<(), Error> {
        let uri = format!("/mowers/{}", mower.id());
        let document = self
            .get::<schemas::automower::JsonApiDataDocument>(&uri, traffic)
            .await?;
        mower.replace_mower(document.data.attributes).await;
        Ok(())
    }

    /// Read all work areas of the mower with a single request and store them.
    async fn refresh_work_areas(&self, mower: &Mower, traffic: Traffic) -> Result<(), Error> {
        let uri = format!("/mowers/{}/workAreas", mower.id());
        let document = match self
            .get::<schemas::automower::JsonApiDataListDocumentWorkAreas>(&uri, traffic)
            .await
        {
            Ok(document) => document,
            Err(error) if error.is_not_found() => {
                // The work areas are gone, but it could be the whole mower that is. The mower read
                // tells, and is rate limited, unlike a repeated work area read.
                mower.replace_work_areas(Vec::new()).await;
                mower.request_refresh(Scope {
                    mower: true,
                    ..Scope::default()
                });
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let work_areas = document
            .data
            .into_iter()
            .map(|mut area| {
                area.attributes.work_area_id = Some(area.id);
                area.attributes
            })
            .collect();
        mower.replace_work_areas(work_areas).await;
        Ok(())
    }
}

struct Waiter {
    scope: Scope,
    done: Box<dyn Fn(&schemas::automower::MowerData) -> bool + Send>,
}

pub(crate) struct Mower {
    id: String,
    data: Mutex<schemas::automower::MowerData>,
    changed: watch::Sender<u64>,
    refresh_requested: Notify,
    requested_scope: std::sync::Mutex<Scope>,
    waiters_changed: Notify,
    waiters: std::sync::Mutex<std::collections::BTreeMap<u64, Waiter>>,
    next_waiter: std::sync::atomic::AtomicU64,
}

/// Returned by `Mower::wait_for`. The waiting is over when this is dropped.
pub(crate) struct ChangeWait {
    mower: Arc<Mower>,
    id: u64,
}

impl Drop for ChangeWait {
    fn drop(&mut self) {
        self.mower.waiters.lock().unwrap().remove(&self.id);
        self.mower.waiters_changed.notify_one();
    }
}

impl Mower {
    pub(crate) fn new(id: String, data: schemas::automower::MowerData) -> Self {
        let (changed, _) = watch::channel(0);
        Self {
            id,
            data: Mutex::new(data),
            changed,
            refresh_requested: Notify::new(),
            requested_scope: Default::default(),
            waiters_changed: Notify::new(),
            waiters: Default::default(),
            next_waiter: Default::default(),
        }
    }

    /// Have what is in `scope` read now.
    pub(crate) fn request_refresh(&self, scope: Scope) {
        let mut requested = self.requested_scope.lock().unwrap();
        *requested = requested.union(scope);
        self.refresh_requested.notify_one();
    }

    /// Have what is in `scope` read at a quicker pace until `done` is satisfied with the mower data
    /// or the returned handle is dropped, whichever comes first.
    ///
    /// Writes to the mower take a while to be reflected by the API. The caller knows what it is
    /// waiting for, so it decides when to stop. All waiters of the mower share the same reads.
    pub(crate) fn wait_for(
        self: &Arc<Self>,
        scope: Scope,
        done: impl Fn(&schemas::automower::MowerData) -> bool + Send + 'static,
    ) -> ChangeWait {
        let id = self
            .next_waiter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.waiters.lock().unwrap().insert(
            id,
            Waiter {
                scope,
                done: Box::new(done),
            },
        );
        self.waiters_changed.notify_one();
        ChangeWait {
            mower: Arc::clone(self),
            id,
        }
    }

    fn has_waiters(&self) -> bool {
        !self.waiters.lock().unwrap().is_empty()
    }

    /// What the waiters need to be read from the API.
    fn waiters_scope(&self) -> Scope {
        self.waiters
            .lock()
            .unwrap()
            .values()
            .fold(Scope::default(), |scope, waiter| scope.union(waiter.scope))
    }

    /// Forget about the waiters that are satisfied by the current data.
    async fn notify_waiters(&self) {
        let data = self.snapshot().await;
        self.waiters
            .lock()
            .unwrap()
            .retain(|_, waiter| !(waiter.done)(&data));
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) async fn snapshot(&self) -> schemas::automower::MowerData {
        self.data.lock().await.clone()
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    fn notify_changed(&self) {
        self.changed.send_modify(|revision| *revision += 1);
    }

    /// Replace everything with freshly read mower data.
    ///
    /// The work areas are the exception, as the mower data only has summaries of them. They are
    /// read separately.
    pub(crate) async fn replace_mower(&self, mut new: schemas::automower::MowerData) {
        let changed = {
            let mut data = self.data.lock().await;
            new.work_areas = data.work_areas.take();
            let differs = *data != new;
            if differs {
                *data = new;
            }
            differs
        };
        if changed {
            self.notify_changed();
        }
    }

    /// Record what the API said about the mower's connection to the cloud service. Returns
    /// whether that was news.
    async fn set_connected(&self, connected: bool) -> bool {
        let changed = {
            let mut data = self.data.lock().await;
            replace(&mut data.metadata.connected, connected)
        };
        if changed {
            self.notify_changed();
        }
        changed
    }

    pub(crate) async fn replace_work_areas(&self, work_areas: Vec<schemas::automower::WorkArea>) {
        let changed = {
            let mut data = self.data.lock().await;
            let differs = data.work_areas.as_ref() != Some(&work_areas);
            if differs {
                data.work_areas = Some(work_areas);
            }
            differs
        };
        if changed {
            self.notify_changed();
        }
    }

    pub(crate) async fn apply_event(&self, event: &schemas::websocket::Event) -> bool {
        use schemas::websocket::Event;
        let (changed, mower_state_changed, disconnected) = {
            let mut data = self.data.lock().await;
            let mut changed = false;
            let mut mower_state_changed = false;
            match event {
                Event::BatteryEventV2 { attributes, .. } => {
                    if let Some(value) = attributes
                        .battery
                        .as_ref()
                        .and_then(|battery| battery.battery_percent)
                    {
                        changed |= replace(&mut data.battery.battery_percent, value);
                    }
                }
                Event::CalendarEventV2 { attributes, .. } => {
                    if let (Some(calendar), Some(work_areas)) =
                        (attributes.calendar.as_ref(), data.work_areas.as_mut())
                    {
                        let has_unassigned = calendar
                            .tasks
                            .iter()
                            .any(|task| task.work_area_id.is_none());
                        for area in work_areas {
                            let tasks = calendar
                                .tasks
                                .iter()
                                .filter(|task| task.work_area_id == area.work_area_id)
                                .cloned()
                                .collect::<Vec<_>>();
                            if !has_unassigned || !tasks.is_empty() {
                                let calendar = schemas::automower::CalendarWorkArea { tasks };
                                if area.calendar.as_ref() != Some(&calendar) {
                                    area.calendar = Some(calendar);
                                    changed = true;
                                }
                            }
                        }
                    }
                }
                Event::CuttingHeightEventV2 { attributes, .. } => {
                    if let Some(value) = attributes
                        .cutting_height
                        .as_ref()
                        .and_then(|height| height.height)
                    {
                        let settings = data.settings.get_or_insert_with(empty_settings);
                        changed |= replace(&mut settings.cutting_height, Some(value));
                    }
                }
                Event::HeadlightsEventV2 { attributes, .. } => {
                    if let Some(value) = attributes.headlight.as_ref() {
                        let settings = data.settings.get_or_insert_with(empty_settings);
                        if settings.headlight.as_ref() != Some(value) {
                            settings.headlight = Some(value.clone());
                            changed = true;
                        }
                    }
                }
                Event::MowerEventV2 { attributes, .. } => {
                    if let Some(mower) = attributes.mower.as_ref() {
                        let previous_state = (
                            data.mower.mode.clone(),
                            data.mower.activity.clone(),
                            data.mower.state.clone(),
                            data.mower.work_area_id,
                        );
                        changed |= replace_some(&mut data.mower.mode, mower.mode.as_ref());
                        changed |= replace_some(&mut data.mower.activity, mower.activity.as_ref());
                        changed |= replace_optional(
                            &mut data.mower.inactive_reason,
                            mower.inactive_reason.as_ref(),
                        );
                        changed |= replace_some(&mut data.mower.state, mower.state.as_ref());
                        changed |= replace_optional(
                            &mut data.mower.work_area_id,
                            mower.work_area_id.as_ref(),
                        );
                        mower_state_changed = previous_state
                            != (
                                data.mower.mode.clone(),
                                data.mower.activity.clone(),
                                data.mower.state.clone(),
                                data.mower.work_area_id,
                            );
                        changed |=
                            replace_optional(&mut data.mower.error_code, mower.error_code.as_ref());
                        changed |= replace_optional(
                            &mut data.mower.error_code_timestamp,
                            mower.error_code_timestamp.as_ref(),
                        );
                        changed |= replace_optional(
                            &mut data.mower.is_error_confirmable,
                            mower.is_error_confirmable.as_ref(),
                        );
                    }
                }
                Event::PlannerEventV2 { attributes, .. } => {
                    if let Some(planner) = attributes.planner.as_ref() {
                        changed |= replace_some(
                            &mut data.planner.next_start_timestamp,
                            planner.next_start_timestamp.as_ref(),
                        );
                        if let Some(value) = planner.r#override.as_ref()
                            && data.planner.r#override.as_ref().map(|item| &item.action)
                                != Some(&value.action)
                        {
                            data.planner.r#override = Some(schemas::automower::PlannerOverride {
                                action: value.action.clone(),
                            });
                            changed = true;
                        }
                        changed |= replace_some(
                            &mut data.planner.restricted_reason,
                            planner.restricted_reason.as_ref(),
                        );
                        changed |= replace_optional(
                            &mut data.planner.external_reason,
                            planner.external_reason.as_ref(),
                        );
                    }
                }
                Event::PositionEventV2 { attributes, .. } => {
                    if let Some(position) = attributes.position.as_ref() {
                        let positions = data.positions.get_or_insert_with(Vec::new);
                        if positions.last().map(|last| (last.latitude, last.longitude))
                            != Some((position.latitude, position.longitude))
                        {
                            positions.push(position.clone());
                            changed = true;
                        }
                    }
                }
                Event::MessageEventV2 { .. } => {}
            }
            (changed, mower_state_changed, !data.metadata.connected)
        };
        if changed {
            self.notify_changed();
        }
        if disconnected {
            // Only a connected mower has events to report. Read what the API says now, rather
            // than act on this event alone, which would not tell about anything else that changed
            // while the mower was away.
            self.request_refresh(Scope {
                mower: true,
                ..Scope::default()
            });
        }
        mower_state_changed
    }
}

fn event_mower_id(event: &schemas::websocket::Event) -> &str {
    use schemas::websocket::Event::*;
    match event {
        BatteryEventV2 { id, .. }
        | CalendarEventV2 { id, .. }
        | CuttingHeightEventV2 { id, .. }
        | HeadlightsEventV2 { id, .. }
        | MessageEventV2 { id, .. }
        | MowerEventV2 { id, .. }
        | PlannerEventV2 { id, .. }
        | PositionEventV2 { id, .. } => id,
    }
}

fn replace<T: PartialEq>(current: &mut T, new: T) -> bool {
    if *current == new {
        false
    } else {
        *current = new;
        true
    }
}

fn replace_some<T: Clone + PartialEq>(current: &mut T, new: Option<&T>) -> bool {
    new.is_some_and(|new| replace(current, new.clone()))
}

fn replace_optional<T: Clone + PartialEq>(current: &mut Option<T>, new: Option<&T>) -> bool {
    new.is_some_and(|new| replace(current, Some(new.clone())))
}

fn empty_settings() -> schemas::automower::Settings {
    schemas::automower::Settings {
        cutting_height: None,
        headlight: None,
        timer: None,
    }
}
