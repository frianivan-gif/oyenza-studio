//! Direct Google Calendar/Gmail and Microsoft Graph sync for Today.
//!
//! The worker is lazy: it is started by `Services::calendar_watch` the first
//! time Today opens or a connect button is pressed. OAuth tokens are sealed by
//! Windows DPAPI. Calendar data and message contents live only in this worker
//! and the UI state, never in the store or a disk cache.

use crate::commands::{CalendarCmd, CalendarProvider};
use crate::events::{AppEvent, CalendarEvent, EventSink};
use crate::services::http::{Client, FetchError, MtaGuard, Response};
use poni_core::agenda::{self, Answer, CalendarSource, Event, Flight, Source, Sources, ASK_DAYS};
use poni_core::datetime::{civil_from_days, days_from_civil};
use poni_core::pairdrop::keys::b64u;
use poni_core::urlenc::{encode, with_query};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use windows::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_ALG_HANDLE, BCRYPT_USE_SYSTEM_PREFERRED_RNG};

const USER_AGENT: &str = concat!("OyenzaStudio/", env!("CARGO_PKG_VERSION"), " (+https://github.com/lucacadalora/oyenza-studio)");
const TIMEOUT: Duration = Duration::from_secs(8);
const AUTH_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const REFRESH_GAP: Duration = Duration::from_secs(30);
const EVERY: Duration = Duration::from_secs(5 * 60);
const FAILURE_GAP: Duration = Duration::from_secs(60);
const MAX_GMAIL_MESSAGES: u64 = 50;

/// Public OAuth identifiers are not secrets and are intentionally compiled
/// into the desktop app.
pub const GOOGLE_CLIENT_ID: &str = "90102326478-1gb0nkqr3brdgnb9pb8qeeloq07qhav9.apps.googleusercontent.com";
pub const MICROSOFT_CLIENT_ID: &str = "a7ca793e-420d-4339-acdd-7d448c458c59";

const GOOGLE_AUTHORIZE: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const GOOGLE_TOKEN: &str = "https://oauth2.googleapis.com/token";
const GOOGLE_EVENTS: &str = "https://www.googleapis.com/calendar/v3/calendars/primary/events";
const GMAIL_MESSAGES: &str = "https://gmail.googleapis.com/gmail/v1/users/me/messages";
const MICROSOFT_AUTHORIZE: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/authorize";
const MICROSOFT_TOKEN: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
const GRAPH_CALENDAR_VIEW: &str = "https://graph.microsoft.com/v1.0/me/calendarView";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Activity {
    /// Today is visible and the user has not locked the session or turned the
    /// display off.
    pub open: bool,
    pub in_use: bool,
    pub saver: bool,
}
pub struct CalendarService {
    shared: Arc<Shared>,
}

impl CalendarService {
    pub fn start(sink: EventSink) -> io::Result<Self> {
        let shared = Arc::new(Shared { q: Mutex::new(Queue::default()), cv: Condvar::new(), cancel: Arc::new(AtomicBool::new(false)) });
        let worker = shared.clone();
        std::thread::Builder::new()
            .name("poni-calendar".into())
            .spawn(move || worker_main(worker, sink))
            .map_err(|e| io::Error::other(format!("could not start the calendar thread: {e}")))?;
        Ok(Self { shared })
    }

    pub fn send(&self, cmd: CalendarCmd) {
        match cmd {
            CalendarCmd::Connect(_) => self.shared.cancel.store(false, Ordering::Release),
            CalendarCmd::Cancel => self.shared.cancel.store(true, Ordering::Release),
            _ => {}
        }
        self.shared.lock().cmds.push_back(cmd);
        self.shared.cv.notify_all();
    }

    pub fn set_activity(&self, activity: Activity) {
        // OAuth was explicitly started by the user. Keep its callback listener
        // alive if Today collapses while the browser is in front; only lock or
        // display-off should cancel an in-flight sign-in automatically.
        if !activity.in_use {
            self.shared.cancel.store(true, Ordering::Release);
        }
        let mut q = self.shared.lock();
        if q.activity != activity {
            q.activity = activity;
            drop(q);
            self.shared.cv.notify_all();
        }
    }
}

impl Drop for CalendarService {
    fn drop(&mut self) {
        self.shared.cancel.store(true, Ordering::Release);
        self.shared.lock().shutdown = true;
        self.shared.cv.notify_all();
    }
}

#[derive(Default)]
struct Queue {
    cmds: VecDeque<CalendarCmd>,
    activity: Activity,
    shutdown: bool,
}

struct Shared {
    q: Mutex<Queue>,
    cv: Condvar,
    cancel: Arc<AtomicBool>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.q.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn wait_for<'a>(&self, g: MutexGuard<'a, Queue>, timeout: Option<Duration>) -> MutexGuard<'a, Queue> {
        match timeout {
            Some(d) => match self.cv.wait_timeout(g, d) {
                Ok((g, _)) => g,
                Err(p) => p.into_inner().0,
            },
            None => self.cv.wait(g).unwrap_or_else(|p| p.into_inner()),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredToken {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    expires_at: i64,
}

struct Worker {
    sink: EventSink,
    client: Option<Client>,
    google: Option<StoredToken>,
    outlook: Option<StoredToken>,
    next_fetch: Instant,
    last_fetch: Option<Instant>,
    was_eligible: bool,
    cancel: Arc<AtomicBool>,
}

fn worker_main(shared: Arc<Shared>, sink: EventSink) {
    let _com = MtaGuard::new();
    let now = Instant::now();
    let mut worker = Worker { sink, client: None, google: None, outlook: None, next_fetch: now, last_fetch: None, was_eligible: false, cancel: shared.cancel.clone() };
    worker.restore();
    loop {
        let (cmds, activity) = {
            let mut q = shared.lock();
            loop {
                if q.shutdown {
                    return;
                }
                if !q.cmds.is_empty() {
                    break;
                }
                let now = Instant::now();
                match worker.next_due(q.activity) {
                    Some(t) if t <= now => break,
                    Some(t) => q = shared.wait_for(q, Some(t - now)),
                    None => q = shared.wait_for(q, None),
                }
            }
            (q.cmds.drain(..).collect::<Vec<_>>(), q.activity)
        };
        for cmd in cmds {
            worker.run(cmd);
        }
        worker.due(activity);
    }
}

impl Worker {
    fn send(&self, event: CalendarEvent) {
        self.sink.send(AppEvent::Calendar(event));
    }

    fn client(&mut self) -> Result<&Client, String> {
        if self.client.is_none() {
            self.client = Some(Client::private(USER_AGENT).map_err(|e| e.to_string())?);
        }
        Ok(self.client.as_ref().expect("client was just made"))
    }

    fn restore(&mut self) {
        self.google = load_token(CalendarProvider::Google);
        self.outlook = load_token(CalendarProvider::Outlook);
        if self.google.is_some() {
            self.send(CalendarEvent::Restored { provider: CalendarProvider::Google });
        }
        if self.outlook.is_some() {
            self.send(CalendarEvent::Restored { provider: CalendarProvider::Outlook });
        }
    }

    fn has_token(&self) -> bool {
        self.google.is_some() || self.outlook.is_some()
    }

    fn next_due(&mut self, activity: Activity) -> Option<Instant> {
        let eligible = activity.open && activity.in_use && !activity.saver;
        if eligible && !self.was_eligible {
            self.next_fetch = self.last_fetch.map_or(Instant::now(), |at| (at + REFRESH_GAP).max(Instant::now()));
        }
        self.was_eligible = eligible;
        (eligible && self.has_token()).then_some(self.next_fetch)
    }

    fn run(&mut self, cmd: CalendarCmd) {
        match cmd {
            CalendarCmd::Connect(provider) => self.connect(provider),
            CalendarCmd::Disconnect(provider) => self.disconnect(provider),
            CalendarCmd::Cancel => self.cancel.store(true, Ordering::Release),
            CalendarCmd::Refresh => self.next_fetch = Instant::now(),
        }
    }

    fn due(&mut self, activity: Activity) {
        if activity.open && activity.in_use && !activity.saver && self.has_token() && Instant::now() >= self.next_fetch {
            self.poll();
        }
    }

    fn connect(&mut self, provider: CalendarProvider) {
        let Some(client_id) = client_id(provider).filter(|id| !id.starts_with("REPLACE_WITH_")) else {
            self.send(CalendarEvent::AuthFailed { provider, detail: "OAuth client ID is not configured yet".into() });
            return;
        };
        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => listener,
            Err(e) => {
                self.send(CalendarEvent::AuthFailed { provider, detail: format!("couldn't open the local sign-in callback: {e}") });
                return;
            }
        };
        let port = match listener.local_addr() {
            Ok(addr) => addr.port(),
            Err(e) => {
                self.send(CalendarEvent::AuthFailed { provider, detail: e.to_string() });
                return;
            }
        };
        // Match the IPv4 listener exactly. On Windows, `localhost` may resolve
        // to ::1 first while this listener is bound to 127.0.0.1.
        let redirect = format!("http://127.0.0.1:{port}/oauth/callback");
        let Some(verifier_bytes) = random_bytes::<32>() else {
            self.send(CalendarEvent::AuthFailed { provider, detail: "Windows couldn't generate the sign-in verifier".into() });
            return;
        };
        let verifier = b64u(&verifier_bytes);
        let challenge = b64u(&poni_core::sha256::sha256(verifier.as_bytes()));
        let Some(state_bytes) = random_bytes::<32>() else {
            self.send(CalendarEvent::AuthFailed { provider, detail: "Windows couldn't generate the sign-in state".into() });
            return;
        };
        let state = b64u(&state_bytes);
        let url = authorize_url(provider, client_id, &redirect, &state, &challenge);
        self.send(CalendarEvent::Connecting { provider });
        crate::shell::open(&url);

        let callback = match wait_for_callback(&listener, &redirect, &state, AUTH_TIMEOUT, &self.cancel) {
            Ok(code) => code,
            Err(e) => {
                self.send(CalendarEvent::AuthFailed { provider, detail: e });
                return;
            }
        };
        match self.exchange(provider, &callback, &redirect, &verifier) {
            Ok(token) => {
                if save_token(provider, &token).is_err() {
                    self.send(CalendarEvent::AuthFailed { provider, detail: "couldn't save the encrypted sign-in".into() });
                    return;
                }
                self.set_token(provider, Some(token));
                self.send(CalendarEvent::Connected { provider });
                self.next_fetch = Instant::now();
            }
            Err(e) => self.send(CalendarEvent::AuthFailed { provider, detail: e }),
        }
    }

    fn exchange(&mut self, provider: CalendarProvider, code: &str, redirect: &str, verifier: &str) -> Result<StoredToken, String> {
        let client_id = client_id(provider).ok_or_else(|| "OAuth client ID is not configured yet".to_string())?;
        let body = form(&[
            ("client_id", client_id),
            ("code", code),
            ("code_verifier", verifier),
            ("grant_type", "authorization_code"),
            ("redirect_uri", redirect),
        ]);
        let endpoint = token_endpoint(provider);
        let response = self.client()?.post_bytes(endpoint, &[], body.as_bytes(), "application/x-www-form-urlencoded", TIMEOUT).map_err(|e| e.to_string())?;
        if response.status != 200 {
            return Err(oauth_rejection(provider, response.status, &response.body));
        }
        parse_token(&response.body, None)
    }

    fn disconnect(&mut self, provider: CalendarProvider) {
        self.set_token(provider, None);
        if let Err(e) = crate::services::secret::delete(&token_path_buf(provider)) {
            crate::pwarn!("calendar: couldn't remove the {} token ({e})", provider_name(provider));
        }
        self.send(CalendarEvent::Disconnected { provider });
        self.next_fetch = Instant::now();
    }

    fn token(&self, provider: CalendarProvider) -> Option<&StoredToken> {
        match provider {
            CalendarProvider::Google => self.google.as_ref(),
            CalendarProvider::Outlook => self.outlook.as_ref(),
        }
    }

    fn set_token(&mut self, provider: CalendarProvider, token: Option<StoredToken>) {
        match provider {
            CalendarProvider::Google => self.google = token,
            CalendarProvider::Outlook => self.outlook = token,
        }
    }

    fn access_token(&mut self, provider: CalendarProvider) -> Result<String, TokenFailure> {
        let Some(current) = self.token(provider).cloned() else { return Err(TokenFailure::Auth("not connected".into())) };
        let now = crate::clock::unix_now();
        if !current.access_token.is_empty() && current.expires_at > now + 60 {
            return Ok(current.access_token);
        }
        let Some(refresh_token) = current.refresh_token.clone() else {
            return Err(TokenFailure::Auth("the sign-in expired; connect again".into()));
        };
        let client_id = client_id(provider).ok_or_else(|| TokenFailure::Other("OAuth client ID is not configured yet".into()))?;
        let body = form(&[("client_id", client_id), ("refresh_token", &refresh_token), ("grant_type", "refresh_token")]);
        let response = self
            .client()
            .map_err(TokenFailure::Other)?
            .post_bytes(token_endpoint(provider), &[], body.as_bytes(), "application/x-www-form-urlencoded", TIMEOUT)
            .map_err(|e| TokenFailure::Other(e.to_string()))?;
        if response.status == 400 || response.status == 401 {
            return Err(TokenFailure::Auth("the sign-in expired; connect again".into()));
        }
        if response.status != 200 {
            return Err(TokenFailure::Other(format!("token refresh failed (HTTP {})", response.status)));
        }
        let token = parse_token(&response.body, Some(&refresh_token)).map_err(TokenFailure::Other)?;
        let access = token.access_token.clone();
        if let Err(e) = save_token(provider, &token) {
            crate::pwarn!("calendar: couldn't save refreshed {} token ({e})", provider_name(provider));
        }
        self.set_token(provider, Some(token));
        Ok(access)
    }

    fn poll(&mut self) {
        self.last_fetch = Some(Instant::now());
        let range = query_range();
        let mut answer = Answer {
            day: range.today.clone(),
            days: ASK_DAYS,
            through: Some(range.through.clone()),
            weeks: Some(true),
            apps: Sources { googlecalendar: Source::Off, gmail: Source::Off, outlook: Source::Off },
            events: Vec::new(),
            flights: Vec::new(),
        };
        let mut any_success = false;
        let mut attempted = false;

        if self.google.is_some() {
            attempted = true;
            match self.fetch_google(&range) {
                Ok(result) => {
                    answer.apps.googlecalendar = result.calendar_status;
                    answer.apps.gmail = result.gmail_status;
                    answer.events.extend(result.events);
                    answer.flights.extend(result.flights);
                    any_success |= result.calendar_status == Source::On || result.gmail_status == Source::On;
                    if let Some(detail) = result.calendar_error {
                        self.send(CalendarEvent::Failed { provider: CalendarProvider::Google, detail });
                    }
                    if let Some(detail) = result.gmail_error {
                        self.send(CalendarEvent::Failed { provider: CalendarProvider::Google, detail });
                    }
                }
                Err(TokenFailure::Auth(detail)) => {
                    self.set_token(CalendarProvider::Google, None);
                    let _ = crate::services::secret::delete(&token_path_buf(CalendarProvider::Google));
                    self.send(CalendarEvent::Disconnected { provider: CalendarProvider::Google });
                    self.send(CalendarEvent::Failed { provider: CalendarProvider::Google, detail });
                }
                Err(TokenFailure::Other(detail)) => self.send(CalendarEvent::Failed { provider: CalendarProvider::Google, detail }),
            }
        }

        if self.outlook.is_some() {
            attempted = true;
            match self.fetch_outlook(&range) {
                Ok(events) => {
                    answer.apps.outlook = Source::On;
                    answer.events.extend(events);
                    any_success = true;
                }
                Err(TokenFailure::Auth(detail)) => {
                    self.set_token(CalendarProvider::Outlook, None);
                    let _ = crate::services::secret::delete(&token_path_buf(CalendarProvider::Outlook));
                    self.send(CalendarEvent::Disconnected { provider: CalendarProvider::Outlook });
                    self.send(CalendarEvent::Failed { provider: CalendarProvider::Outlook, detail });
                }
                Err(TokenFailure::Other(detail)) => {
                    answer.apps.outlook = Source::Failed;
                    self.send(CalendarEvent::Failed { provider: CalendarProvider::Outlook, detail });
                }
            }
        }

        dedup_events(&mut answer.events);
        if any_success {
            self.send(CalendarEvent::Data { answer, at: crate::clock::unix_now() });
            self.next_fetch = Instant::now() + EVERY;
        } else if attempted {
            self.next_fetch = Instant::now() + FAILURE_GAP;
        } else {
            self.next_fetch = Instant::now() + EVERY;
        }
    }

    fn fetch_google(&mut self, range: &QueryRange) -> Result<GoogleResult, TokenFailure> {
        let token = self.access_token(CalendarProvider::Google)?;
        let offset = range.offset_min;
        let calendar = match google_events(self.client().map_err(TokenFailure::Other)?, &token, range, offset) {
            Ok(events) => (events, Source::On, None),
            Err(FetchFailure::Auth(e)) => return Err(TokenFailure::Auth(e)),
            Err(FetchFailure::Other(e)) => (Vec::new(), Source::Failed, Some(e)),
        };
        let gmail = match gmail_flights(self.client().map_err(TokenFailure::Other)?, &token, range) {
            Ok(flights) => (flights, Source::On, None),
            Err(FetchFailure::Auth(e)) => return Err(TokenFailure::Auth(e)),
            Err(FetchFailure::Other(e)) => (Vec::new(), Source::Failed, Some(e)),
        };
        Ok(GoogleResult {
            events: calendar.0,
            calendar_status: calendar.1,
            calendar_error: calendar.2,
            flights: gmail.0,
            gmail_status: gmail.1,
            gmail_error: gmail.2,
        })
    }

    fn fetch_outlook(&mut self, range: &QueryRange) -> Result<Vec<Event>, TokenFailure> {
        let token = self.access_token(CalendarProvider::Outlook)?;
        graph_events(self.client().map_err(TokenFailure::Other)?, &token, range, range.offset_min).map_err(|e| match e {
            FetchFailure::Auth(e) => TokenFailure::Auth(e),
            FetchFailure::Other(e) => TokenFailure::Other(e),
        })
    }
}

struct GoogleResult {
    events: Vec<Event>,
    calendar_status: Source,
    calendar_error: Option<String>,
    flights: Vec<Flight>,
    gmail_status: Source,
    gmail_error: Option<String>,
}

#[derive(Debug)]
enum TokenFailure {
    Auth(String),
    Other(String),
}

#[derive(Debug)]
enum FetchFailure {
    Auth(String),
    Other(String),
}

struct QueryRange {
    today: String,
    through: String,
    start_utc: String,
    end_utc: String,
    offset_min: i32,
}

fn query_range() -> QueryRange {
    let local = crate::clock::local_now();
    let unix = crate::clock::unix_now();
    let offset_min = poni_core::oyenza::offset_minutes(&local, unix);
    let today_num = days_from_civil(local.year, local.month, local.day);
    let end_num = today_num + i64::from(ASK_DAYS);
    QueryRange {
        today: format!("{:04}-{:02}-{:02}", local.year, local.month, local.day),
        through: agenda::day_key(end_num - 1),
        start_utc: utc_stamp(today_num, -offset_min * 60),
        end_utc: utc_stamp(end_num, -offset_min * 60),
        offset_min,
    }
}

fn utc_stamp(day: i64, seconds: i32) -> String {
    let total = day * 86_400 + i64::from(seconds);
    let day = total.div_euclid(86_400);
    let sod = total.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", sod / 3600, (sod / 60) % 60, sod % 60)
}

fn google_events(client: &Client, token: &str, range: &QueryRange, offset_min: i32) -> Result<Vec<Event>, FetchFailure> {
    let auth = format!("Bearer {token}");
    let mut page: Option<String> = None;
    let mut out = Vec::new();
    loop {
        let mut url = with_query(
            GOOGLE_EVENTS,
            &[
                ("timeMin", range.start_utc.as_str()),
                ("timeMax", range.end_utc.as_str()),
                ("singleEvents", "true"),
                ("orderBy", "startTime"),
                ("maxResults", "2500"),
                ("timeZone", "UTC"),
            ],
        );
        if let Some(token) = &page {
            url.push_str("&pageToken=");
            url.push_str(&encode(token));
        }
        let response = client.get_with_headers(&url, &[("Authorization", auth.as_str())], TIMEOUT).map_err(fetch_error)?;
        let value = json_response(response, 200)?;
        if let Some(items) = value.get("items").and_then(Value::as_array) {
            for item in items {
                if let Some(event) = parse_google_event(item, offset_min) {
                    out.push(event);
                }
            }
        }
        page = value.get("nextPageToken").and_then(Value::as_str).map(str::to_string);
        if page.is_none() {
            break;
        }
    }
    Ok(out)
}

fn parse_google_event(item: &Value, offset_min: i32) -> Option<Event> {
    let start = item.get("start")?;
    let end = item.get("end")?;
    let all_day = start.get("date").and_then(Value::as_str).is_some();
    let (start, end) = if all_day {
        (start.get("date")?.as_str()?.to_string(), end.get("date")?.as_str()?.to_string())
    } else {
        (local_event_time(start.get("dateTime")?.as_str()?, offset_min)?, local_event_time(end.get("dateTime")?.as_str()?, offset_min)?)
    };
    Some(Event {
        title: item.get("summary").and_then(Value::as_str).unwrap_or("Busy").to_string(),
        start,
        end,
        all_day,
        place: item.get("location").and_then(Value::as_str).map(str::to_string),
        join: google_join(item),
        link: item.get("htmlLink").and_then(Value::as_str).map(str::to_string),
        source: CalendarSource::Google,
    })
}

fn google_join(item: &Value) -> Option<String> {
    item.get("hangoutLink")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            item.get("conferenceData")?.get("entryPoints")?.as_array()?.iter().find_map(|entry| {
                (entry.get("entryPointType").and_then(Value::as_str) == Some("video")).then(|| entry.get("uri")?.as_str().map(str::to_string)).flatten()
            })
        })
}

fn graph_events(client: &Client, token: &str, range: &QueryRange, offset_min: i32) -> Result<Vec<Event>, FetchFailure> {
    let auth = format!("Bearer {token}");
    let start = range.start_utc.clone();
    let end = range.end_utc.clone();
    let mut url = with_query(
        GRAPH_CALENDAR_VIEW,
        &[
            ("startDateTime", start.as_str()),
            ("endDateTime", end.as_str()),
            ("$top", "1000"),
            ("$select", "subject,start,end,isAllDay,location,onlineMeeting,webLink"),
        ],
    );
    let mut out = Vec::new();
    loop {
        let response = client
            .get_with_headers(&url, &[("Authorization", auth.as_str()), ("Prefer", "outlook.timezone=\"UTC\"")], TIMEOUT)
            .map_err(fetch_error)?;
        let value = json_response(response, 200)?;
        if let Some(items) = value.get("value").and_then(Value::as_array) {
            for item in items {
                if let Some(event) = parse_graph_event(item, offset_min) {
                    out.push(event);
                }
            }
        }
        let Some(next) = value.get("@odata.nextLink").and_then(Value::as_str) else { break };
        url = next.to_string();
    }
    Ok(out)
}

fn parse_graph_event(item: &Value, offset_min: i32) -> Option<Event> {
    let start = item.get("start")?.get("dateTime")?.as_str()?;
    let end = item.get("end")?.get("dateTime")?.as_str()?;
    let all_day = item.get("isAllDay").and_then(Value::as_bool).unwrap_or(false);
    let start = if all_day { start.get(..10)?.to_string() } else { local_event_time(start, offset_min)? };
    let end = if all_day { end.get(..10)?.to_string() } else { local_event_time(end, offset_min)? };
    Some(Event {
        title: item.get("subject").and_then(Value::as_str).unwrap_or("Busy").to_string(),
        start,
        end,
        all_day,
        place: item.get("location").and_then(|v| v.get("displayName")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string),
        join: item.get("onlineMeeting").and_then(|v| v.get("joinUrl")).and_then(Value::as_str).map(str::to_string),
        link: item.get("webLink").and_then(Value::as_str).map(str::to_string),
        source: CalendarSource::Outlook,
    })
}

fn gmail_flights(client: &Client, token: &str, range: &QueryRange) -> Result<Vec<Flight>, FetchFailure> {
    let auth = format!("Bearer {token}");
    let before = agenda::day_num(&range.through).map(|day| agenda::day_key(day + 1)).unwrap_or_else(|| range.through.clone());
    let q = format!("after:{} before:{} {{flight itinerary booking \"e-ticket\"}}", &range.today.replace('-', "/"), &before.replace('-', "/"));
    let max_results = MAX_GMAIL_MESSAGES.to_string();
    let list_url = with_query(GMAIL_MESSAGES, &[("q", q.as_str()), ("maxResults", max_results.as_str())]);
    let response = client.get_with_headers(&list_url, &[("Authorization", auth.as_str())], TIMEOUT).map_err(fetch_error)?;
    let list = json_response(response, 200)?;
    let Some(messages) = list.get("messages").and_then(Value::as_array) else { return Ok(Vec::new()) };
    let mut flights = Vec::new();
    for message in messages.iter().take(MAX_GMAIL_MESSAGES as usize) {
        let Some(id) = message.get("id").and_then(Value::as_str) else { continue };
        let url = format!("{GMAIL_MESSAGES}/{}?format=full", encode(id));
        let response = client.get_with_headers(&url, &[("Authorization", auth.as_str())], TIMEOUT).map_err(fetch_error)?;
        let value = json_response(response, 200)?;
        let text = gmail_text(&value);
        if let Some(flight) = parse_flight(&text, &range.today, &range.through) {
            if !flights.iter().any(|old: &Flight| old.day == flight.day && old.flight == flight.flight && old.from == flight.from && old.to == flight.to) {
                flights.push(flight);
            }
        }
    }
    Ok(flights)
}

fn gmail_text(value: &Value) -> String {
    let mut out = String::new();
    if let Some(snippet) = value.get("snippet").and_then(Value::as_str) {
        out.push_str(snippet);
        out.push('\n');
    }
    fn visit(value: &Value, out: &mut String) {
        if let Some(data) = value.get("body").and_then(|v| v.get("data")).and_then(Value::as_str) {
            if let Some(bytes) = poni_core::pairdrop::keys::b64u_decode(data) {
                out.push_str(&String::from_utf8_lossy(&bytes));
                out.push('\n');
            }
        }
        if let Some(parts) = value.get("parts").and_then(Value::as_array) {
            for part in parts {
                visit(part, out);
            }
        }
        if let Some(payload) = value.get("payload") {
            visit(payload, out);
        }
    }
    visit(value, &mut out);
    out
}

fn parse_flight(text: &str, default_day: &str, through: &str) -> Option<Flight> {
    let tokens: Vec<&str> = text.split(|c: char| !c.is_ascii_alphanumeric()).filter(|s| !s.is_empty()).collect();
    let mut airports = Vec::new();
    let mut flight_no = None;
    for (i, token) in tokens.iter().enumerate() {
        if token.len() == 3 && token.bytes().all(|b| b.is_ascii_uppercase()) && !airport_noise(token) {
            airports.push(*token);
        }
        if flight_no.is_none() {
            let split = token.bytes().position(|b| b.is_ascii_digit());
            if let Some(i) = split.filter(|i| (2..=3).contains(i)) {
                let (airline, number) = token.split_at(i);
                if airline.bytes().all(|b| b.is_ascii_uppercase()) && number.len() >= 2 && number.len() <= 4 && number.bytes().all(|b| b.is_ascii_digit()) {
                    flight_no = Some(token.to_string());
                }
            }
            if flight_no.is_none() {
                if let Some(number) = tokens.get(i + 1).filter(|number| (2..=4).contains(&number.len()) && number.bytes().all(|b| b.is_ascii_digit())) {
                    if (2..=3).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_uppercase()) {
                        flight_no = Some(format!("{token}{number}"));
                    }
                }
            }
        }
    }
    let date = find_flight_date(text);
    let depart = find_flight_time(text);
    let day = date.or_else(|| Some(default_day.to_string()))?;
    let day_num = agenda::day_num(&day)?;
    if day_num < agenda::day_num(default_day)? || day_num > agenda::day_num(through)? || airports.len() < 2 {
        return None;
    }
    Some(Flight {
        day: Some(day),
        flight: flight_no,
        airline: None,
        from: airports[0].to_string(),
        to: airports[1].to_string(),
        from_city: String::new(),
        to_city: String::new(),
        depart,
        arrive: None,
        arrive_day: None,
        from_terminal: None,
    })
}

fn airport_noise(token: &str) -> bool {
    matches!(token, "THE" | "AND" | "FROM" | "TO" | "AIR" | "FLY" | "FLIGHT" | "DATE" | "TIME" | "BOOKING" | "ITINERARY" | "CONFIRMATION" | "DEPART" | "ARRIVE")
}

fn digits(bytes: &[u8], start: usize, count: usize) -> Option<u32> {
    let mut value = 0;
    for b in bytes.get(start..start + count)? {
        if !b.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u32::from(*b - b'0');
    }
    Some(value)
}

fn find_flight_date(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    for i in 0..bytes.len() {
        if i + 10 <= bytes.len() && matches!(bytes[i + 4], b'-' | b'/') && bytes[i + 7] == bytes[i + 4] {
            if let (Some(year), Some(month), Some(day)) = (digits(bytes, i, 4), digits(bytes, i + 5, 2), digits(bytes, i + 8, 2)) {
                let candidate = format!("{year:04}-{month:02}-{day:02}");
                if agenda::day_num(&candidate).is_some() {
                    return Some(candidate);
                }
            }
        }
        if i + 10 <= bytes.len() && matches!(bytes[i + 2], b'-' | b'/') && bytes[i + 5] == bytes[i + 2] {
            if let (Some(day), Some(month), Some(year)) = (digits(bytes, i, 2), digits(bytes, i + 3, 2), digits(bytes, i + 6, 4)) {
                let candidate = format!("{year:04}-{month:02}-{day:02}");
                if agenda::day_num(&candidate).is_some() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn find_flight_time(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    for i in 0..bytes.len().saturating_sub(4) {
        if bytes[i + 2] != b':' || (i > 0 && bytes[i - 1].is_ascii_digit()) || bytes.get(i + 5).is_some_and(|b| b.is_ascii_digit()) {
            continue;
        }
        let (Some(hour), Some(minute)) = (digits(bytes, i, 2), digits(bytes, i + 3, 2)) else { continue };
        if hour < 24 && minute < 60 {
            return Some(format!("{hour:02}:{minute:02}"));
        }
    }
    None
}

fn json_response(response: Response, expected: u16) -> Result<Value, FetchFailure> {
    if response.status == 401 || response.status == 403 {
        return Err(FetchFailure::Auth(format!("provider rejected the sign-in (HTTP {})", response.status)));
    }
    if response.status != expected {
        return Err(FetchFailure::Other(format!("provider returned HTTP {}", response.status)));
    }
    serde_json::from_str(&response.body).map_err(|e| FetchFailure::Other(format!("unreadable provider response: {e}")))
}

fn fetch_error(error: FetchError) -> FetchFailure {
    FetchFailure::Other(error.to_string())
}

fn local_event_time(iso: &str, offset_min: i32) -> Option<String> {
    let b = iso.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let number = |range: std::ops::Range<usize>| iso.get(range).and_then(|s| s.parse::<i64>().ok());
    let (y, m, d, h, min, sec) = (number(0..4)?, number(5..7)?, number(8..10)?, number(11..13)?, number(14..16)?, number(17..19)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || h > 23 || min > 59 || sec > 60 {
        return None;
    }
    // Google includes `Z` or an explicit offset. Graph returns fractional
    // seconds and, with the UTC Prefer header above, may omit the suffix;
    // an omitted suffix is therefore UTC too.
    let tail = iso.get(19..)?;
    let input_offset = if tail.is_empty() || tail == "Z" || (tail.ends_with('Z') && tail[..tail.len() - 1].chars().all(|c| c == '.' || c.is_ascii_digit())) {
        0
    } else if let Some(relative) = tail.as_bytes().iter().position(|b| *b == b'+' || *b == b'-') {
        let sign_at = 19 + relative;
        if iso.len() != sign_at + 6 || iso.as_bytes().get(sign_at + 3) != Some(&b':') {
            return None;
        }
        let sign = if iso.as_bytes()[sign_at] == b'+' { 1 } else { -1 };
        let hours: i32 = iso.get(sign_at + 1..sign_at + 3)?.parse().ok()?;
        let mins: i32 = iso.get(sign_at + 4..sign_at + 6)?.parse().ok()?;
        if hours > 23 || mins > 59 {
            return None;
        }
        (hours * 60 + mins).checked_mul(sign)?
    } else if tail.chars().all(|c| c == '.' || c.is_ascii_digit()) {
        0
    } else {
        return None;
    };
    let utc = days_from_civil(y as i32, m as u8, d as u8) * 86_400 + h * 3600 + min * 60 + sec - i64::from(input_offset) * 60 + i64::from(offset_min) * 60;
    let (y, m, d) = civil_from_days(utc.div_euclid(86_400));
    let day_seconds = utc.rem_euclid(86_400);
    Some(format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", day_seconds / 3600, (day_seconds / 60) % 60))
}

fn dedup_events(events: &mut Vec<Event>) {
    let mut merged: Vec<Event> = Vec::with_capacity(events.len());
    for event in events.drain(..) {
        let key = (normalize(&event.title), event.start.clone(), event.end.clone());
        if let Some(old) = merged.iter_mut().find(|old| (normalize(&old.title), old.start.clone(), old.end.clone()) == key) {
            if old.place.is_none() {
                old.place = event.place;
            }
            if old.join.is_none() {
                old.join = event.join;
            }
            if old.link.is_none() {
                old.link = event.link;
            }
        } else {
            merged.push(event);
        }
    }
    *events = merged;
}

fn normalize(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn client_id(provider: CalendarProvider) -> Option<&'static str> {
    Some(match provider {
        CalendarProvider::Google => GOOGLE_CLIENT_ID,
        CalendarProvider::Outlook => MICROSOFT_CLIENT_ID,
    })
}

fn token_endpoint(provider: CalendarProvider) -> &'static str {
    match provider {
        CalendarProvider::Google => GOOGLE_TOKEN,
        CalendarProvider::Outlook => MICROSOFT_TOKEN,
    }
}

fn authorize_url(provider: CalendarProvider, client_id: &str, redirect: &str, state: &str, challenge: &str) -> String {
    let (scope, extra) = match provider {
        CalendarProvider::Google => ("openid email https://www.googleapis.com/auth/calendar.readonly https://www.googleapis.com/auth/gmail.readonly", [("access_type", "offline"), ("prompt", "consent")]),
        CalendarProvider::Outlook => ("openid profile email offline_access Calendars.Read", [("access_type", ""), ("prompt", "select_account")]),
    };
    let mut url = with_query(
        match provider {
            CalendarProvider::Google => GOOGLE_AUTHORIZE,
            CalendarProvider::Outlook => MICROSOFT_AUTHORIZE,
        },
        &[
            ("client_id", client_id),
            ("redirect_uri", redirect),
            ("response_type", "code"),
            ("scope", scope),
            ("state", state),
            ("code_challenge", challenge),
            ("code_challenge_method", "S256"),
        ],
    );
    for (key, value) in extra {
        if !value.is_empty() {
            url.push('&');
            url.push_str(key);
            url.push('=');
            url.push_str(&encode(value));
        }
    }
    url
}

fn form(values: &[(&str, &str)]) -> String {
    values.iter().map(|(key, value)| format!("{key}={}", encode(value))).collect::<Vec<_>>().join("&")
}

fn provider_name(provider: CalendarProvider) -> &'static str {
    match provider {
        CalendarProvider::Google => "Google",
        CalendarProvider::Outlook => "Outlook",
    }
}

fn token_path_buf(provider: CalendarProvider) -> std::path::PathBuf {
    match provider {
        CalendarProvider::Google => crate::paths::google_calendar_token_path(),
        CalendarProvider::Outlook => crate::paths::outlook_calendar_token_path(),
    }
}

fn load_token(provider: CalendarProvider) -> Option<StoredToken> {
    let path = token_path_buf(provider);
    let raw = crate::services::secret::load(&path)?;
    serde_json::from_str(&raw).ok().filter(|t: &StoredToken| !t.access_token.is_empty() || t.refresh_token.is_some())
}

fn save_token(provider: CalendarProvider, token: &StoredToken) -> io::Result<()> {
    let json = serde_json::to_string(token).map_err(io::Error::other)?;
    crate::services::secret::save(&token_path_buf(provider), &json)
}

fn random_bytes<const N: usize>() -> Option<[u8; N]> {
    let mut bytes = [0u8; N];
    let status = unsafe { BCryptGenRandom(BCRYPT_ALG_HANDLE::default(), &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    status.is_ok().then_some(bytes)
}

fn wait_for_callback(listener: &TcpListener, redirect: &str, expected_state: &str, timeout: Duration, cancel: &AtomicBool) -> Result<String, String> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let _ = redirect;
    let path = "/oauth/callback";
    let until = Instant::now() + timeout;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err("sign-in cancelled".into());
        }
        match listener.accept() {
            Ok((mut stream, _)) => return handle_callback(&mut stream, path, expected_state),
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < until => std::thread::sleep(Duration::from_millis(100)),
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Err("sign-in timed out".into()),
            Err(e) => return Err(format!("local sign-in callback failed: {e}")),
        }
    }
}

fn handle_callback(stream: &mut TcpStream, expected_path: &str, expected_state: &str) -> Result<String, String> {
    let mut bytes = [0u8; 8192];
    let n = stream.read(&mut bytes).map_err(|e| e.to_string())?;
    let request = String::from_utf8_lossy(&bytes[..n]);
    let target = request.lines().next().and_then(|line| line.split_whitespace().nth(1)).ok_or_else(|| "invalid browser callback".to_string())?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != expected_path {
        write_callback(stream, "This sign-in link is not for Oyenza Studio.", false);
        return Err("invalid sign-in callback path".into());
    }
    let params = parse_query(query);
    if let Some(error) = params.iter().find(|(key, _)| key == "error").map(|(_, value)| value.clone()) {
        write_callback(stream, "Sign-in was cancelled. You can close this tab.", false);
        return Err(format!("sign-in was rejected ({error})"));
    }
    let state = params.iter().find(|(key, _)| key == "state").map(|(_, value)| value.as_str()).unwrap_or("");
    if state != expected_state {
        write_callback(stream, "This sign-in response is not valid for Oyenza Studio.", false);
        return Err("sign-in state did not match".into());
    }
    let code = params.iter().find(|(key, _)| key == "code").map(|(_, value)| value.clone()).filter(|code| !code.is_empty()).ok_or_else(|| "sign-in returned no authorization code".to_string())?;
    write_callback(stream, "Oyenza Studio is connected. You can close this tab.", true);
    Ok(code)
}

fn write_callback(stream: &mut TcpStream, message: &str, ok: bool) {
    let color = if ok { "#22c55e" } else { "#f97316" };
    let body = format!("<!doctype html><meta charset=utf-8><title>Oyenza Studio</title><body style=\"font:16px system-ui;background:#111;color:#eee;padding:4rem\"><h2 style=\"color:{color}\">{message}</h2></body>");
    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
    let _ = stream.write_all(response.as_bytes());
}

fn parse_query(query: &str) -> Vec<(String, String)> {
    query.split('&').filter_map(|part| {
        let (key, value) = part.split_once('=')?;
        Some((decode(key)?, decode(value)?))
    }).collect()
}

fn decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16)?;
                let lo = (bytes[i + 2] as char).to_digit(16)?;
                out.push((hi * 16 + lo) as u8);
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn parse_token(body: &str, old_refresh: Option<&str>) -> Result<StoredToken, String> {
    let value: Value = serde_json::from_str(body).map_err(|e| format!("unreadable token response: {e}"))?;
    let access_token = value.get("access_token").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| "token response had no access token".to_string())?;
    let expires_in = value.get("expires_in").and_then(Value::as_i64).unwrap_or(3600).clamp(60, 86_400);
    let refresh_token = value.get("refresh_token").and_then(Value::as_str).map(str::to_string).or_else(|| old_refresh.map(str::to_string));
    Ok(StoredToken { access_token: access_token.to_string(), refresh_token, expires_at: crate::clock::unix_now() + expires_in })
}

fn oauth_rejection(provider: CalendarProvider, status: u16, body: &str) -> String {
    let value = serde_json::from_str::<Value>(body).ok();
    let code = value.as_ref().and_then(|v| v.get("error")).and_then(Value::as_str).unwrap_or("unknown_error");
    let description = value.as_ref().and_then(|v| v.get("error_description")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let missing_google_client_secret = provider == CalendarProvider::Google
        && description.is_some_and(|text| text.to_ascii_lowercase().contains("client_secret"));
    let hint = if missing_google_client_secret {
        " This desktop app needs a Google OAuth client of type Desktop app; replace the client ID instead of adding a web client secret."
    } else {
        match (provider, code) {
            (CalendarProvider::Google, "invalid_client") => " Use a Google OAuth client of type Desktop app; web clients require a client secret.",
            (CalendarProvider::Google, "invalid_grant") => " Start a new sign-in; the code may be used, expired, or its redirect/PKCE verifier may not match.",
            _ => "",
        }
    };
    let detail = description.map(|text| format!(": {text}")).unwrap_or_default();
    format!("{} sign-in rejected (HTTP {status}: {code}{detail}).{hint}", provider_name(provider))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_google_and_graph_times_to_the_pc_zone() {
        assert_eq!(local_event_time("2026-12-19T23:30:00Z", 420).as_deref(), Some("2026-12-20 06:30"));
        assert_eq!(local_event_time("2026-12-19T23:30:00+07:00", 420).as_deref(), Some("2026-12-19 23:30"));
        assert_eq!(local_event_time("2026-12-19T03:30:00.0000000", 420).as_deref(), Some("2026-12-19 10:30"));
    }

    #[test]
    fn extracts_the_common_flight_fields_from_gmail_text() {
        let flight = parse_flight("Your flight GA 408 from CGK to DPS departs 2026-12-20 at 19:05", "2026-12-19", "2026-12-25").expect("flight");
        assert_eq!(flight.flight.as_deref(), Some("GA408"));
        assert_eq!(flight.day.as_deref(), Some("2026-12-20"));
        assert_eq!((flight.from.as_str(), flight.to.as_str(), flight.depart.as_deref()), ("CGK", "DPS", Some("19:05")));
    }

    #[test]
    fn merges_duplicate_events_without_losing_provider_details() {
        let mut events = vec![
            Event { title: "Planning".into(), start: "2026-12-20 10:00".into(), end: "2026-12-20 11:00".into(), all_day: false, place: None, join: None, link: None, source: CalendarSource::Google },
            Event { title: " planning ".into(), start: "2026-12-20 10:00".into(), end: "2026-12-20 11:00".into(), all_day: false, place: Some("Room 1".into()), join: Some("https://teams.microsoft.com/sample".into()), link: None, source: CalendarSource::Outlook },
        ];
        dedup_events(&mut events);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].place.as_deref(), Some("Room 1"));
        assert_eq!(events[0].join.as_deref(), Some("https://teams.microsoft.com/sample"));
    }

    #[test]
    fn decodes_oauth_callback_query_values() {
        assert_eq!(parse_query("code=a%2Bb&state=x+y"), vec![("code".into(), "a+b".into()), ("state".into(), "x y".into())]);
    }

    #[test]
    fn explains_google_token_exchange_errors_without_exposing_tokens() {
        let message = oauth_rejection(CalendarProvider::Google, 400, r#"{"error":"invalid_client","error_description":"The OAuth client was not found"}"#);
        assert!(message.contains("invalid_client"));
        assert!(message.contains("Desktop app"));
        assert!(!message.contains("access_token"));
    }
}
