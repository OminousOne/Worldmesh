//! A bot buys an apple from another bot. Each side checks and changes its own purse.

use serde::{Deserialize, Serialize};
use worldmesh::{Bundle, Component, EntityId, Message, Plugin, To, TransactionOutcome, World};

#[derive(Component, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Purse {
    pub coins: u16,
    pub apples: u16,
}

/// Demo command from the debug panel.
#[derive(Message, Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TradeBots {
    pub buyer: EntityId,
    pub seller: EntityId,
}

#[derive(Message, Clone, Copy, Serialize, Deserialize)]
struct BuyApple {
    seller: EntityId,
}

#[derive(Message, Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TradeFinished {
    pub buyer: EntityId,
    pub seller: EntityId,
    pub committed: bool,
}

pub struct Trade;

impl Plugin for Trade {
    fn build(&self, world: &mut World) {
        world
            .visible::<Purse>()
            .event::<TradeFinished>()
            .kind(
                "bot",
                Bundle::new().with(Purse {
                    coins: 2,
                    apples: 2,
                }),
            )
            .command(|me, trade: &TradeBots| {
                me.send_reliable(
                    To::Entity(trade.buyer),
                    BuyApple {
                        seller: trade.seller,
                    },
                );
            })
            .action(|me, buy: &BuyApple, _| {
                if me.has::<Purse>() {
                    let _ = me.transaction(&[buy.seller], *buy);
                }
            })
            .transaction(|entity, buy: &BuyApple, context| {
                let is_buyer = entity.id == context.proposer;
                if !is_buyer && entity.id != buy.seller {
                    return false;
                }
                let Some(purse) = entity.get_mut::<Purse>() else {
                    return false;
                };
                let (coins, apples) = if is_buyer {
                    (purse.coins.checked_sub(1), purse.apples.checked_add(1))
                } else {
                    (purse.coins.checked_add(1), purse.apples.checked_sub(1))
                };
                let (Some(coins), Some(apples)) = (coins, apples) else {
                    return false;
                };
                *purse = Purse { coins, apples };
                true
            })
            .transaction_result(|me, buy: &BuyApple, outcome, _| {
                me.emit(TradeFinished {
                    buyer: me.id,
                    seller: buy.seller,
                    committed: outcome == TransactionOutcome::Committed,
                });
            });
    }
}
