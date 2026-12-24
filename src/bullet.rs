//! Bullet: where we trade.
//!
//! One websocket brings us the order book and (when trading for real) our own
//! order updates and fills. Orders go out as signed transactions through the
//! Bullet SDK.
//!
//! ## Keys and delegation
//!
//! The bot never holds your wallet's own key. In the Bullet app you add a
//! *delegate* key to your account (or let `cargo run -- keygen` make one).
//! A delegate can place and cancel orders for the account, but can't
//! withdraw. If it ever leaks, your funds stay put.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use bullet_rust_sdk::codegen::types::PaginatedResponseUserTradeDataItem;
use bullet_rust_sdk::types::{OrderUpdateData, OrderUpdateMessage};
use bullet_rust_sdk::{
    Client, ClientOrderId, Keypair, ManagedWsConfig, MarketId, Network, NewOrderArgs, OrderIdKind,
    OrderType, OrderbookDepth, PositiveDecimal, ServerMessage, Side as BulletSide, Topic,
    UnixTimestampMicros, UserActionDiscriminants, WsEvent,
};
use rust_decimal::Decimal;

use crate::book::{BookEvent, BookKeeper};
use crate::config::Config;
use crate::events::{Bus, Event, Fill, Order, Side, Stamp};

pub struct Bullet {
    client: Client,
    market_id: MarketId,
    symbol: String,
    /// The account we trade (`None` in dry run).
    account: Option<String>,
    /// Prices must be a multiple of this.
    pub tick: Decimal,
    /// How long each order we place lives.
    quote_ttl: Duration,
}

/// Connect, and start sending the book (and, live, our order updates) to `bus`.
pub async fn connect(config: &Config, bus: Bus) -> Result<Bullet> {
    // Dry run needs no key: the order book is public.
    let keypair = if config.dry_run {
        None
    } else {
        Some(crate::key::load(&config.key_file)?)
    };
    let signer = keypair.as_ref().map(Keypair::address);
    let client = Client::builder()
        .network(Network::from(config.network.as_str()))
        .maybe_endpoint(config.api_url.clone())
        .maybe_keypair(keypair)
        .user_actions(vec![
            UserActionDiscriminants::CancelAndPlaceOrders,
            UserActionDiscriminants::CancelMarketOrders,
        ])
        .build()
        .await
        .context("connecting to Bullet")?;

    let account = match signer {
        Some(signer) => {
            let resolved = client
                .resolve_account_address()
                .await
                .context("checking the key's delegation")?;
            // Refuses a key that isn't a delegate: the bot never runs on a wallet's own key.
            if resolved == signer {
                bail!(
                    "the key in your key file has address {signer}, and that address isn't a delegate.\n  \
                     - Pasted from the Bullet app? Check you copied the PRIVATE key, not the address,\n    \
                       and that network = \"{}\" matches where you created it.\n  \
                     - Made it with keygen? Add it as a delegate here:\n    {}",
                    config.network,
                    delegate_link(&config.network, &signer)
                );
            }
            tracing::info!(signer, account = resolved, "bullet: key is delegated");
            Some(resolved)
        }
        None => None,
    };
    let info = client
        .symbol_info_by_name(&config.symbol)
        .ok_or_else(|| anyhow!("Bullet has no market called {:?}", config.symbol))?;
    let market_id = info.market_id;
    let tick = info
        .tick_size
        .ok_or_else(|| anyhow!("{} has no tick size", config.symbol))?;
    let step = info
        .step_size
        .ok_or_else(|| anyhow!("{} has no size step", config.symbol))?;
    let min_size = info.min_qty.unwrap_or(Decimal::ZERO);
    if config.order_size < min_size {
        bail!(
            "order_size {} is below {}'s minimum of {min_size}",
            config.order_size,
            config.symbol
        );
    }
    if !step.is_zero() && !(config.order_size % step).is_zero() {
        bail!(
            "order_size {} must be a multiple of {}'s size step {step}",
            config.order_size,
            config.symbol
        );
    }
    tracing::info!(symbol = %config.symbol, %tick, %step, %min_size, account = ?account, "bullet: connected");

    // Two connections: the order book on one, our own orders and fills on
    // the other. A flood of book updates can't delay news of a fill, and if
    // one connection drops the other carries on.
    let symbol = config.symbol.clone();
    let mut book = BookKeeper::default();
    let book_topic = Topic::depth(config.symbol.as_str(), OrderbookDepth::D20);
    spawn_socket(&client, book_topic, bus.clone(), move |event| match event {
        WsEvent::Message(msg) => match *msg {
            ServerMessage::DepthUpdate(depth) if depth.symbol == symbol => {
                match book.on_message(&depth) {
                    BookEvent::Updated(book) => Some(Event::Book(
                        book,
                        Stamp::now(Some(depth.event_time), Some(depth.transaction_time)),
                    )),
                    BookEvent::Lost => Some(Event::BookLost),
                    BookEvent::None => None,
                }
            }
            _ => None,
        },
        WsEvent::Reconnecting => {
            book.reset();
            Some(Event::Reconnecting)
        }
        WsEvent::Reconnected | WsEvent::Lagged(_) => {
            book.reset();
            Some(Event::BookLost)
        }
        WsEvent::Disconnected(why) => Some(Event::Disconnected(why)),
        _ => None,
    })
    .await?;

    if let Some(account) = &account {
        let symbol = config.symbol.clone();
        spawn_socket(
            &client,
            Topic::user_orders(account.clone()),
            bus,
            move |event| match event {
                WsEvent::Message(msg) => match *msg {
                    ServerMessage::OrderUpdate(update) => {
                        tracing::debug!(?update, "bullet: order update");
                        order_event(&update, &symbol)
                    }
                    _ => None,
                },
                WsEvent::Reconnecting | WsEvent::Reconnected | WsEvent::Lagged(_) => {
                    Some(Event::Reconnecting)
                }
                WsEvent::Disconnected(why) => Some(Event::Disconnected(why)),
                _ => None,
            },
        )
        .await?;
    }

    Ok(Bullet {
        client,
        market_id,
        symbol: config.symbol.clone(),
        account,
        tick,
        quote_ttl: Duration::from_secs(config.quote_ttl_secs),
    })
}

impl Bullet {
    /// In one request: cancel these orders (by client id) and place these.
    /// A cancel for an order that's already gone (it just filled) is skipped,
    /// not an error. New orders are post-only ("rest on the book or be
    /// rejected", so we only ever earn the spread, never pay to cross it), and
    /// each expires after `quote_ttl_secs`: if the bot dies, its quotes stop
    /// being fillable on their own.
    pub async fn cancel_and_place(&self, cancels: &[u64], places: &[Order]) -> Result<()> {
        let cancels = cancels
            .iter()
            .map(|&id| OrderIdKind::Client(ClientOrderId(id)))
            .collect();
        let places = places
            .iter()
            .map(new_order_args)
            .collect::<Result<Vec<_>>>()?;
        let expiry = SystemTime::now().duration_since(UNIX_EPOCH)? + self.quote_ttl;
        let expiry = UnixTimestampMicros::from_micros(i64::try_from(expiry.as_micros())?);
        self.client
            .cancel_and_place_orders(self.market_id, cancels, places, Some(expiry), None)
            .await?;
        Ok(())
    }

    /// Cancel every order we have on this market, tracked or not.
    pub async fn cancel_all(&self) -> Result<()> {
        self.client
            .cancel_market_orders(self.market_id, None)
            .await?;
        Ok(())
    }

    /// Our fills on this market since `since_unix_us`, from the exchange's
    /// own record (the most recent 1000).
    pub async fn fills_since(&self, since_unix_us: u64) -> Result<Vec<Fill>> {
        let account = self
            .account
            .as_deref()
            .ok_or_else(|| anyhow!("no account in dry run"))?;
        let page = self
            .client
            .user_trades(
                Some(account),
                None,
                None,
                Some(1000),
                Some(i64::try_from(since_unix_us).context("start_time out of range")?),
                Some(&self.symbol),
            )
            .await
            .context("reading userTrades")?
            .into_inner();
        page.data.iter().map(fill_from_trade).collect()
    }

    /// Our position according to the exchange (positive = long).
    pub async fn position(&self) -> Result<Decimal> {
        let account = self
            .account
            .as_deref()
            .ok_or_else(|| anyhow!("no account in dry run"))?;
        let info = self
            .client
            .account_info(account)
            .await
            .context("reading the account (has it been funded?)")?
            .into_inner();
        Ok(info
            .positions
            .iter()
            .find(|p| p.symbol == self.symbol)
            .map_or(Decimal::ZERO, |p| p.position_amt))
    }
}

/// One of our orders as Bullet wants it: post-only, tagged with our client id.
fn new_order_args(o: &Order) -> Result<NewOrderArgs> {
    Ok(NewOrderArgs {
        price: PositiveDecimal::try_from(o.price).map_err(|e| anyhow!("price {}: {e}", o.price))?,
        size: PositiveDecimal::try_from(o.size).map_err(|e| anyhow!("size {}: {e}", o.size))?,
        side: match o.side {
            Side::Buy => BulletSide::Bid,
            Side::Sell => BulletSide::Ask,
        },
        order_type: OrderType::PostOnly,
        reduce_only: false,
        client_order_id: Some(ClientOrderId(o.client_id)),
        pending_tpsl_pair: None,
    })
}

/// We ping each connection every second and Bullet answers every ping, so a
/// healthy connection is never quiet for long. This long without hearing
/// anything means it's dead: reconnect.
const DEAD_AFTER: Duration = Duration::from_secs(3);

/// Open one websocket subscribed to `topic`, and send what `handle` makes of
/// each message to `bus`. The SDK reconnects (and resubscribes) and sends
/// heartbeat pings by itself.
async fn spawn_socket(
    client: &Client,
    topic: Topic,
    bus: Bus,
    mut handle: impl FnMut(WsEvent) -> Option<Event> + Send + 'static,
) -> Result<()> {
    let config = ManagedWsConfig::builder()
        .idle_timeout(DEAD_AFTER)
        .heartbeat_interval(Duration::from_secs(1))
        .build();
    let ws = client
        .connect_ws_managed()
        .config(config)
        .call()
        .await
        .context("opening Bullet websocket")?;
    let (tx, mut rx) = ws.split();
    tx.subscribe(vec![topic], None).context("subscribing")?;
    tokio::spawn(async move {
        let _keep_tx = tx;
        loop {
            let event = match rx.recv().await {
                Some(event) => handle(event),
                None => Some(Event::Disconnected("websocket closed".into())),
            };
            let done = matches!(event, Some(Event::Disconnected(_)));
            if let Some(event) = event
                && bus.send(event).is_err()
            {
                return;
            }
            if done {
                return;
            }
        }
    });
    Ok(())
}

/// Convert a `GET /fapi/v1/userTrades` row into a [`Fill`]. A row doesn't say
/// whether the order is now finished, so these never clear a resting order; if
/// one did finish, the next cancel for it fails and the bot pulls and requotes.
fn fill_from_trade(row: &PaginatedResponseUserTradeDataItem) -> Result<Fill> {
    let side = match row.side.as_str() {
        "BUY" => Side::Buy,
        "SELL" => Side::Sell,
        other => bail!("userTrades: unknown side {other:?}"),
    };
    Ok(Fill {
        trade_id: row.id,
        client_id: row.client_order_id,
        side,
        price: row.price,
        size: row.qty,
        fee: row.commission,
        order_finished: false,
    })
}

/// Turn one of our order updates into an [`Event`].
fn order_event(update: &OrderUpdateMessage, symbol: &str) -> Option<Event> {
    match &update.order {
        OrderUpdateData::TradeFill(fill) if fill.common.symbol == symbol => {
            let side = match fill.side.as_str() {
                "BUY" => Side::Buy,
                "SELL" => Side::Sell,
                other => {
                    tracing::error!("bullet: fill with unknown side {other:?}, ignoring it");
                    return None;
                }
            };
            Some(Event::Fill(Fill {
                trade_id: fill.trade_id,
                client_id: fill.common.client_order_id,
                side,
                price: fill.last_filled_price,
                size: fill.last_filled_qty,
                fee: fill.commission,
                order_finished: fill.common.status == "FILLED",
            }))
        }
        OrderUpdateData::Cancel(cancel) if cancel.common.symbol == symbol => cancel
            .common
            .client_order_id
            .map(|client_id| Event::OrderGone { client_id }),
        OrderUpdateData::PlaceOrder(placed) if placed.common.symbol == symbol => placed
            .common
            .client_order_id
            .map(|client_id| Event::OrderLive {
                client_id,
                stamp: Stamp::now(
                    Some(update.event_time),
                    Some(placed.common.transaction_time),
                ),
            }),
        _ => None,
    }
}

/// A link that opens the Bullet app's delegate page with this key filled in.
pub fn delegate_link(network: &str, signer: &str) -> String {
    let host = if network == "testnet" {
        "https://app.testnet.bullet.xyz"
    } else {
        "https://app.bullet.xyz"
    };
    format!("{host}/delegate-accounts?delegate={signer}&name=hft-for-dummies")
}

#[cfg(test)]
mod tests {
    use bullet_rust_sdk::codegen::types::PaginatedResponseUserTrade;

    use super::*;

    fn parse_user_trades(body: &str) -> Result<Vec<Fill>> {
        let page: PaginatedResponseUserTrade =
            serde_json::from_str(body).context("reading userTrades")?;
        page.data.iter().map(fill_from_trade).collect()
    }

    #[test]
    fn reads_fills_from_the_exchange_record() {
        // A real row from mainnet (the fill our websocket missed on 2026-10-29).
        let body = r#"{"data":[{"symbol":"SOL-USD","id":23168826,"orderId":5599961285,"clientOrderId":1793276669648035,"side":"SELL","price":"100.52","qty":"0.05","quoteQty":"5.026","realizedPnl":"0","commission":"0","commissionAsset":"USDC","time":1793277010300319,"positionSide":"BOTH","buyer":false,"maker":true,"isDegen":false,"address":"acct","txHash":"0xtx"}]}"#;
        let fills = parse_user_trades(body).unwrap();
        assert_eq!(fills.len(), 1);
        let f = &fills[0];
        assert_eq!(
            (f.trade_id, f.client_id, f.side),
            (23_168_826, Some(1_793_276_669_648_035), Side::Sell)
        );
        assert_eq!(
            (f.price, f.size),
            (Decimal::new(10052, 2), Decimal::new(5, 2))
        );
        assert!(!f.order_finished);
    }

    #[test]
    fn an_empty_page_is_no_fills() {
        assert!(parse_user_trades(r#"{"data":[]}"#).unwrap().is_empty());
    }
}
