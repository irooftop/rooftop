//! Share links on the internet: a hub ([`hub`], e.g. iroof.top) forwards visitor requests over a
//! WebSocket ([`protocol`]) to the app that published the link ([`client`]). The hub can also lend
//! its Telegram bot to the apps ([`shared_bot`]).

pub mod client;
pub mod hub;
pub mod protocol;
pub mod shared_bot;
