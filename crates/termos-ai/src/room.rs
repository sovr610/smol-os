// SPDX-License-Identifier: GPL-3.0-or-later
//! A conversation and the room it has in the model's window (D-143, D-152,
//! D-158).
//!
//! Everything that was said stays in [`Talk::messages`], which is what is
//! saved. What is *sent* is made from it by [`Talk::sent`], the same bytes
//! each time: a change costs what the provider had cached, and Anthropic's
//! models refuse thinking when something before it has changed. So:
//!
//! - A result of a tool gets no more than its [`Share`] when it is made. The
//!   window can then only fill step by step.
//! - When the next request would not fit, old results are left out, many at
//!   once. What is said in their place is kept and does not change again.
//! - Not those of the running round, which the model has not read yet, and
//!   never the user's words.
//! - When that is not enough, the agent's own notes stand for its older turns
//!   ([`summary`]).

mod summary;

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use termos_core::config::agents::ProviderKind;

pub(crate) use summary::{INSTRUCTIONS, NO_RULES, RULES, TASK, inside, tokens_of_words, words_for};

use crate::history::{LeftOut, Length, Summary};
use crate::provider::{Block, Message, Reply, Role, sent_back};

/// How a text is counted without the model's own tokenizer. Code has about
/// four bytes a token, a lock file two and a half: rather too much than too
/// little.
pub(crate) const BYTES_PER_TOKEN: usize = 3;
/// The same the other way round, until the provider has counted.
const RATE: f64 = 1.0 / BYTES_PER_TOKEN as f64;
/// The most tokens a byte has: the text of some languages, with an old model.
const MOST_RATE: f64 = 1.5;
/// Of fewer bytes no rate is learned: what is around them weighs too much.
const ENOUGH: usize = 1500;
/// What a message costs besides its text: its role, its marks.
const MESSAGE: usize = 16;
/// Results that would save less than this stay.
const WORTH: usize = 200;
/// How what stands for a result begins.
const LEFT_OUT: &str = "[Left out by TermOS to save room: ";
/// The tools whose results are never left out: a skill's text is what the
/// agent was told to do.
pub(crate) const NEVER: &[&str] = &["skill"];
/// The result of a call that never got one.
const NO_RESULT: &str = "cancelled: this call was stopped, and nobody knows how far it came";

/// The result of a call that the user did not allow.
pub(crate) const REFUSED: &str = "the user refused this call; ask them how to go on";

/// Bytes as tokens.
pub(crate) fn tokens(bytes: usize) -> u64 {
    bytes.div_ceil(BYTES_PER_TOKEN) as u64
}

/// How much the results of one round of tool calls may take, in bytes: a
/// quarter of the window each, half of it together.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Share {
    each: usize,
    left: usize,
    least: usize,
}

impl Share {
    /// Less of a file or an output is of little use.
    const LEAST: usize = 2048;
    /// Enough to say what it is and how to get the rest: for a round of more
    /// calls than there is room for, or before the conversation ends here.
    const CRUMB: usize = 300;

    /// Of a model that takes `window` tokens, for text of `rate` tokens a byte.
    /// Unknown: only the tools' own limits count.
    fn new(window: Option<u64>, rate: f64, least: usize) -> Self {
        let Some(window) = window else {
            return Self {
                each: usize::MAX,
                left: usize::MAX,
                least,
            };
        };
        let bytes = (window as f64 / rate) as usize;
        Self {
            each: (bytes / 4).max(least),
            left: (bytes / 2).max(least),
            least,
        }
    }

    /// The most for the next result, when `calls` are still to come, it
    /// included. What one does not need is there for those after it.
    pub(crate) fn next(&self, calls: usize) -> usize {
        (self.left / calls.max(1))
            .clamp(self.least, self.each)
            .min(self.left)
            .max(Self::CRUMB)
    }

    pub(crate) fn took(&mut self, bytes: usize) {
        if self.left != usize::MAX {
            self.left = self.left.saturating_sub(bytes);
        }
    }
}

/// A conversation, and what of it is sent.
#[derive(Debug)]
pub(crate) struct Talk {
    /// All of it, as it was said.
    pub(crate) messages: Vec<Message>,
    /// The results that are not sent whole, in the order of their places.
    shortened: Vec<LeftOut>,
    /// The thinking before this message is not sent from the next turn on.
    thinking_from: usize,
    /// The same, in this turn.
    left_from: usize,
    /// The provider is asked to drop the thinking that no longer fits.
    drop_thinking: bool,
    /// After the last answer.
    length: Option<Length>,
    /// It is the provider's own number, not one that was corrected since.
    counted: bool,
    /// How many tokens a byte of the last results had. Text differs: a file of
    /// code has a quarter, one of data can have three times as many.
    rate: f64,
    kind: ProviderKind,
    /// Whose own blocks the provider takes back.
    takes_back: Option<&'static str>,
    /// The bytes of the system prompt and the tools.
    fixed: usize,
    summaries: Vec<Summary>,
    /// The message made from them, and its bytes. Empty without a summary.
    opening: Vec<Block>,
    opening_size: usize,
    /// How it was before the messages of the user that have no answer.
    before: Option<Before>,
}

/// A conversation as it was before a message, to take that back.
#[derive(Debug)]
struct Before {
    kept: Kept,
    counted: bool,
    /// How many texts of the user stood in its last message.
    texts: usize,
}

/// Results that could be left out, and the tokens that would save: in all, and
/// of what the provider has counted.
#[derive(Debug, Default)]
struct Outs {
    all: Vec<LeftOut>,
    saved: f64,
    of_counted: f64,
}

/// What of a conversation is saved besides its messages.
#[derive(Debug, Clone, Default)]
pub(crate) struct Kept {
    pub(crate) shortened: Vec<LeftOut>,
    pub(crate) summaries: Vec<Summary>,
    pub(crate) thinking_from: usize,
    pub(crate) length: Option<Length>,
}

impl Talk {
    /// `fixed`: how many bytes the system prompt and the tools have.
    pub(crate) fn new(
        kind: ProviderKind,
        takes_back: Option<&'static str>,
        fixed: usize,
        messages: Vec<Message>,
        kept: Kept,
    ) -> Self {
        let all = kept.summaries.len();
        let summaries = summary::fitting(kept.summaries, &messages);
        let starts = summaries.last().map_or(0, |s| s.to);
        // Of another file, or one that was changed.
        let holds =
            |l: &Length| (starts..=messages.len()).contains(&l.messages) && summaries.len() == all;
        let mut talk = Self {
            shortened: kept.shortened,
            thinking_from: kept.thinking_from,
            left_from: kept.thinking_from,
            drop_thinking: false,
            length: kept.length.filter(holds),
            counted: false,
            rate: RATE,
            messages,
            kind,
            takes_back,
            fixed,
            summaries,
            opening: Vec::new(),
            opening_size: 0,
            before: None,
        };
        talk.open();
        // There can be another server than when it was counted.
        if let Some(then) = talk.length.map(|l| l.fixed).filter(|f| *f > 0) {
            talk.fixed = then;
            talk.has_other_tools(fixed);
        }
        talk
    }

    /// The tools were made to fit after it began.
    pub(crate) fn set_fixed(&mut self, bytes: usize) {
        self.fixed = bytes;
    }

    /// The model is offered other tools from now on: what was counted with
    /// those before is so much longer or shorter.
    pub(crate) fn has_other_tools(&mut self, bytes: usize) {
        let more = (bytes as f64 - self.fixed as f64) * self.rate_of_all();
        let lengths = self.length.iter_mut();
        // Also of the conversation that comes back with `u`.
        let before = self.before.iter_mut().flat_map(|b| {
            b.counted = false;
            b.kept.length.iter_mut()
        });
        for l in lengths.chain(before) {
            l.tokens = (l.tokens as f64 + more).max(0.0) as u64;
        }
        self.counted = false;
        self.fixed = bytes;
    }

    /// What goes with every request, however short the conversation is, in
    /// tokens: the instructions and the tools.
    pub(crate) fn instructions_and_tools(&self) -> u64 {
        tokens(self.fixed)
    }

    pub(crate) fn kept(&self) -> Kept {
        Kept {
            shortened: self.shortened.clone(),
            summaries: self.summaries.clone(),
            thinking_from: self.thinking_from,
            length: self.length.map(|l| Length {
                fixed: self.fixed,
                ..l
            }),
        }
    }

    pub(crate) fn drop_thinking(&self) -> bool {
        self.drop_thinking
    }

    /// The room for the results of one round, when the model takes `window`
    /// tokens.
    pub(crate) fn share(&self, window: Option<u64>) -> Share {
        Share::new(window, self.rate, Share::LEAST)
    }

    /// What the user says begins a turn.
    pub(crate) fn turn_begins(&mut self, said: Vec<Block>) {
        if self.before.is_none() {
            self.before = Some(Before {
                kept: self.kept(),
                counted: self.counted,
                texts: self.unanswered_texts(),
            });
        }
        self.left_from = self.thinking_from;
        self.drop_thinking = false;
        match self.messages.last_mut() {
            // There was no answer to the last one: it is added to it.
            Some(m) if m.role == Role::User => {
                m.content.extend(said.iter().cloned());
                let more = said.iter().map(size).sum();
                let all = self.messages.len();
                if let Some(l) = self.length.as_mut().filter(|l| l.messages == all) {
                    l.tokens += tokens(more);
                    self.counted = false;
                }
            }
            _ => self.messages.push(Message {
                role: Role::User,
                content: said,
            }),
        }
    }

    /// The model's answer: kept when there is something in it, for an empty
    /// message is refused the next time. Whether it was.
    pub(crate) fn answered(&mut self, reply: &Reply) -> bool {
        let says = says_something(&reply.message.content);
        let read = reply.usage.input + reply.usage.cache_read + reply.usage.cache_write;
        self.weigh(read);
        // Thinking that does not go back takes no room later.
        let content = &reply.message.content;
        let is_opaque = |b: &&Block| matches!(b, Block::Opaque { .. });
        let all_back = content.iter().filter(is_opaque).count()
            == sent_back(self.takes_back, content)
                .filter(is_opaque)
                .count();
        let wrote = if all_back && says {
            reply.usage.output
        } else if says {
            let back = sent_back(self.takes_back, content).map(size);
            tokens(back.sum()).min(reply.usage.output)
        } else {
            0
        };
        if says {
            self.messages.push(reply.message.clone());
            self.before = None;
        }
        // Not every server counts.
        if read > 0 {
            self.length = Some(Length {
                messages: self.messages.len(),
                tokens: read + wrote,
                cleared: reply.cleared.map_or(0, |c| c.tokens),
                ..Length::default()
            });
            self.counted = true;
        }
        says
    }

    /// The conversation as it was just sent has `all` tokens: how many a byte
    /// of what came after the last answer has.
    fn weigh(&mut self, all: u64) {
        let new = self.new_bytes();
        let Some(before) = self.length.filter(|_| self.counted) else {
            return;
        };
        if new >= ENOUGH && all > before.tokens {
            let rate = (all - before.tokens) as f64 / new as f64;
            self.rate = rate.clamp(RATE, MOST_RATE);
        }
    }

    /// How long the next request is, in tokens: what the provider counted
    /// last, and an estimate of what came after it.
    pub(crate) fn length(&self) -> u64 {
        self.length_at(self.rate)
    }

    /// The same if what came after it were code or prose.
    pub(crate) fn length_of_plain_text(&self) -> u64 {
        self.length_at(RATE)
    }

    fn length_at(&self, rate: f64) -> u64 {
        let known = self.length.map_or(tokens(self.always()), |l| l.tokens);
        known + (self.new_bytes() as f64 * rate).ceil() as u64
    }

    /// The bytes that came after the last answer.
    pub(crate) fn new_bytes(&self) -> usize {
        self.bytes_from(self.length.map_or(self.starts(), |l| l.messages))
    }

    /// The bytes that go with every request: the system prompt, the tools, and
    /// what stands for the older part.
    fn always(&self) -> usize {
        self.fixed + self.opening_size
    }

    /// The first message that is sent as it is.
    fn starts(&self) -> usize {
        self.summaries.last().map_or(0, |s| s.to)
    }

    /// The request that was refused had `sent` tokens, or more than `limit`.
    pub(crate) fn was_too_long(&mut self, sent: Option<u64>, limit: Option<u64>) {
        let at_least = limit.map_or(0, |l| l + l / 10);
        let all = sent.unwrap_or_else(|| self.length().max(at_least));
        self.weigh(all);
        self.length = Some(Length {
            messages: self.messages.len(),
            tokens: all,
            ..Length::default()
        });
        self.counted = false;
    }

    /// Of the messages from `from` up to `to`, as they are sent.
    fn bytes(&self, from: usize, to: usize) -> usize {
        let all = from..to.min(self.messages.len());
        all.map(|i| self.size_of(i, self.left_from)).sum()
    }

    fn bytes_from(&self, from: usize) -> usize {
        self.bytes(from, self.messages.len())
    }

    /// Of one message, when thinking before `left_from` is not sent.
    fn size_of(&self, message: usize, left_from: usize) -> usize {
        let there = |b: &&Block| message >= left_from || !is_thinking(b);
        let sent = sent_back(self.takes_back, &self.messages[message].content);
        let whole = MESSAGE + sent.filter(there).map(size).sum::<usize>();
        let at = self.shortened.partition_point(|l| l.message < message);
        let less = self.shortened[at..]
            .iter()
            .take_while(|l| l.message == message);
        let saved = less.filter_map(|l| {
            let whole = self.result(l.message, l.block)?.2;
            whole.len().checked_sub(l.instead.len())
        });
        whole.saturating_sub(saved.sum())
    }

    /// The tool, its input and its whole result at this place.
    fn result(&self, message: usize, block: usize) -> Option<(&str, &Value, &str)> {
        let Block::ToolResult {
            tool_use_id,
            content,
            ..
        } = self.messages.get(message)?.content.get(block)?
        else {
            return None;
        };
        let asked = &self.messages.get(message.checked_sub(1)?)?.content;
        asked.iter().find_map(|b| match b {
            Block::ToolUse { id, name, input } if id == tool_use_id => {
                Some((name.as_str(), input, content.as_str()))
            }
            _ => None,
        })
    }

    fn instead_of(&self, message: usize, block: usize) -> Option<&str> {
        let at = |l: &LeftOut| (l.message, l.block);
        let i = self
            .shortened
            .binary_search_by_key(&(message, block), at)
            .ok()?;
        Some(&self.shortened[i].instead)
    }

    /// Sends `instead` in place of a result from now on.
    fn shorten(&mut self, message: usize, block: usize, instead: String) {
        let at = |l: &LeftOut| (l.message, l.block);
        let new = LeftOut {
            message,
            block,
            instead,
        };
        match self.shortened.binary_search_by_key(&(message, block), at) {
            Ok(i) => self.shortened[i] = new,
            Err(i) => self.shortened.insert(i, new),
        }
    }

    /// How many tokens a byte has of what the provider was sent last, with what
    /// it left out itself.
    fn rate_of_all(&self) -> f64 {
        let Some(counted) = self.length else {
            return RATE;
        };
        let bytes = self.always() + self.bytes(self.starts(), counted.messages);
        let tokens = counted.tokens + counted.cleared;
        // What was counted may be odd.
        (tokens as f64 / bytes.max(1) as f64).clamp(0.2, 0.7)
    }

    /// Leaves out the oldest results until the conversation has `goal`
    /// tokens, as far as that is possible. How many went.
    pub(crate) fn leave_out(&mut self, goal: u64) -> usize {
        let outs = self.outs(goal);
        if outs.all.is_empty() {
            return 0;
        }
        let gone = outs.all.len();
        for l in outs.all {
            self.shorten(l.message, l.block, l.instead);
        }
        if let Some(l) = &mut self.length {
            l.tokens = l.tokens.saturating_sub(outs.of_counted as u64);
        }
        self.counted = false;
        self.thinking_is_stale();
        gone
    }

    /// What [`Talk::leave_out`] would leave out.
    fn outs(&self, goal: u64) -> Outs {
        let counted = self.length.map_or(0, |l| l.messages);
        // What the provider counted is of its own tokens: so many a byte.
        let rate = self.rate_of_all();
        let mut now = self.length() as f64;
        let mut outs = Outs::default();
        // The last message has what the model has not read yet.
        for message in self.starts()..self.messages.len().saturating_sub(1) {
            for block in 0..self.messages[message].content.len() {
                if now <= goal as f64 {
                    return outs;
                }
                let Some((tool, input, whole)) = self.result(message, block) else {
                    continue;
                };
                let instead = self.instead_of(message, block);
                // A server can say the same words, to stay.
                let is_gone = |i: &str| i.starts_with(LEFT_OUT) && !i.contains('\n');
                if NEVER.contains(&tool) || instead.is_some_and(is_gone) {
                    continue;
                }
                let is = instead.unwrap_or(whole);
                let instead = placeholder(tool, input, is);
                let less = is.len().saturating_sub(instead.len());
                if less < WORTH {
                    continue;
                }
                let saved = if message < counted {
                    outs.of_counted += less as f64 * rate;
                    less as f64 * rate
                } else {
                    less as f64 * self.rate
                };
                now -= saved;
                outs.saved += saved;
                outs.all.push(LeftOut {
                    message,
                    block,
                    instead,
                });
            }
        }
        outs
    }

    /// Cuts the results that the model has not read yet to their share of
    /// `window` tokens: they were too much together, or the window was not
    /// known when they were made. `cut` makes a result fit into so many bytes.
    /// How many are shorter.
    pub(crate) fn cut_unread(
        &mut self,
        window: u64,
        cut: &mut dyn FnMut(&str, &Value, &str, usize) -> String,
    ) -> usize {
        let Some(message) = self.messages.len().checked_sub(1) else {
            return 0;
        };
        let places: Vec<usize> = (0..self.messages[message].content.len())
            .filter(|b| self.result(message, *b).is_some())
            .collect();
        let mut share = Share::new(Some(window), self.rate, Share::CRUMB);
        let mut shorter = 0;
        for (n, block) in places.iter().enumerate() {
            let room = share.next(places.len() - n);
            let Some((tool, input, whole)) = self.result(message, *block) else {
                continue;
            };
            let is = self.instead_of(message, *block).unwrap_or(whole);
            let (was, now) = if NEVER.contains(&tool) || is.len() <= room {
                (is.len(), None)
            } else {
                (is.len(), Some(cut(tool, input, whole, room)))
            };
            let Some(now) = now.filter(|now| now.len() < was) else {
                share.took(was);
                continue;
            };
            share.took(now.len());
            if let Some(l) = self.length.as_mut().filter(|l| l.messages > message) {
                let less = (was - now.len()) as f64 * self.rate;
                l.tokens = l.tokens.saturating_sub(less as u64);
            }
            self.shorten(message, *block, now);
            shorter += 1;
        }
        shorter
    }

    /// What the model read before it thought is not the same any more, and
    /// Anthropic's models refuse such thinking. All there is of it goes with
    /// the next turn. While a round of tools runs, the model needs the
    /// thinking of this one: there the provider drops what does not fit.
    pub(crate) fn thinking_is_stale(&mut self) {
        if self.kind != ProviderKind::Anthropic {
            return;
        }
        self.thinking_from = self.messages.len();
        let of_this_turn = self.messages.iter().skip(self.left_from);
        let thought = of_this_turn.flat_map(|m| &m.content).any(is_thinking);
        if self.in_a_round() && thought {
            self.drop_thinking = true;
        } else {
            self.left_from = self.thinking_from;
        }
    }

    /// The provider does not know how to drop thinking: then all of it goes
    /// now. Whether that changes anything.
    pub(crate) fn leave_out_thinking(&mut self) -> bool {
        let before = (self.left_from, self.drop_thinking);
        self.thinking_from = self.messages.len();
        self.left_from = self.thinking_from;
        self.drop_thinking = false;
        before != (self.left_from, false)
    }

    /// The tools have just run, and the user has said nothing since.
    fn in_a_round(&self) -> bool {
        self.messages.last().is_some_and(|m| {
            let mut all = m.content.iter();
            m.role == Role::User && all.all(|b| matches!(b, Block::ToolResult { .. }))
        })
    }

    /// The conversation as it is sent. Always one that a provider takes: each
    /// call has a result, and no message is empty, whatever was saved.
    pub(crate) fn sent(&self) -> Vec<Message> {
        self.sent_until(self.messages.len())
    }

    /// The same of the messages before `to`.
    fn sent_until(&self, to: usize) -> Vec<Message> {
        let mut instead: BTreeMap<(usize, usize), &str> = BTreeMap::new();
        for l in &self.shortened {
            instead.insert((l.message, l.block), &l.instead);
        }
        let mut out: Vec<Message> = Vec::with_capacity(to);
        if !self.opening.is_empty() {
            out.push(Message {
                role: Role::User,
                content: self.opening.clone(),
            });
        }
        let all = self.messages.iter().enumerate();
        for (i, m) in all.take(to).skip(self.starts()) {
            let mut content = Vec::with_capacity(m.content.len());
            if m.role == Role::Assistant {
                if !says_something(&m.content) {
                    continue;
                }
                let stays = |b: &&Block| {
                    !(is_thinking(b) && i < self.left_from
                        || self.kind == ProviderKind::Anthropic && is_blank(b))
                };
                content.extend(m.content.iter().filter(stays).cloned());
            } else {
                let missing = without_result(out.last(), &m.content);
                let is_result = |b: &&Block| matches!(b, Block::ToolResult { .. });
                let results = m.content.iter().take_while(is_result).count();
                for (n, b) in m.content.iter().enumerate() {
                    let mut b = b.clone();
                    if let (Block::ToolResult { content, .. }, Some(words)) =
                        (&mut b, instead.get(&(i, n)))
                    {
                        (*words).clone_into(content);
                    }
                    content.push(b);
                }
                // Before what the user said.
                content.splice(results..results, missing);
            }
            match out.last_mut() {
                // An empty answer was between them.
                Some(last) if last.role == Role::User && m.role == Role::User => {
                    last.content.extend(content);
                }
                _ => out.push(Message {
                    role: m.role,
                    content,
                }),
            }
        }
        out
    }
}

/// Whether there is more in an answer than thinking.
fn says_something(content: &[Block]) -> bool {
    content.iter().any(|b| match b {
        Block::Text { .. } => !is_blank(b),
        Block::ToolUse { .. } => true,
        // A block of Anthropic's that TermOS does not know.
        Block::Opaque { provider, .. } => provider == "anthropic" && !is_thinking(b),
        Block::Context { .. } | Block::ToolResult { .. } => false,
    })
}

fn size(b: &Block) -> usize {
    match b {
        Block::Text { text } | Block::Context { text, .. } => text.len(),
        Block::ToolUse { id, name, input } => id.len() + name.len() + input.to_string().len(),
        Block::ToolResult {
            tool_use_id,
            content,
            ..
        } => tool_use_id.len() + content.len(),
        Block::Opaque { raw, .. } => raw.to_string().len(),
    }
}

fn is_blank(b: &Block) -> bool {
    matches!(b, Block::Text { text } if text.trim().is_empty())
}

/// Thinking that Anthropic's API checks against what is before it.
fn is_thinking(b: &Block) -> bool {
    let Block::Opaque { provider, raw, .. } = b else {
        return false;
    };
    provider == "anthropic"
        && matches!(
            raw.get("type").and_then(Value::as_str),
            Some("thinking" | "redacted_thinking")
        )
}

/// The calls in `before` that `answers` has no result for: TermOS ended, or
/// a time limit was reached, while they ran.
pub(crate) fn unanswered<'a>(before: &'a Message, answers: &[Block]) -> Vec<&'a str> {
    let has: BTreeSet<&str> = answers
        .iter()
        .filter_map(|b| match b {
            Block::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect();
    let calls = before.content.iter().filter_map(|b| match b {
        Block::ToolUse { id, .. } => Some(id.as_str()),
        _ => None,
    });
    calls.filter(|id| !has.contains(id)).collect()
}

fn without_result(before: Option<&Message>, answers: &[Block]) -> Vec<Block> {
    let Some(before) = before.filter(|m| m.role == Role::Assistant) else {
        return Vec::new();
    };
    let result = |id: &str| Block::ToolResult {
        tool_use_id: id.to_owned(),
        content: NO_RESULT.to_owned(),
        is_error: true,
    };
    unanswered(before, answers)
        .into_iter()
        .map(result)
        .collect()
}

/// What a call was about, in one line: for what stands in place of its
/// result, and for the log its whole result is in.
pub(crate) fn about(tool: &str, input: &Value) -> String {
    let arg = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or_default();
    let what = match tool {
        "read_file" | "list_dir" | "write_file" | "edit_file" => arg("path").to_owned(),
        "search_code" if arg("path").is_empty() => format!("{:?}", arg("pattern")),
        "search_code" => format!("{:?} in {}", arg("pattern"), arg("path")),
        "run_command" => arg("command").to_owned(),
        "fetch_url" => arg("url").to_owned(),
        "read_output" => format!("run {:?}", arg("run")),
        "skill" => arg("name").to_owned(),
        _ => String::new(),
    };
    format!("{tool} {}", one_line(&what)).trim_end().to_owned()
}

/// The same for the record of a summary. What a call of a server was about,
/// only its arguments say.
fn what_it_did(tool: &str, input: &Value) -> String {
    match input.as_object() {
        Some(args) if is_of_a_server(tool) && !args.is_empty() => {
            format!("{tool} {}", in_short(args))
        }
        _ => about(tool, input),
    }
}

/// `args` in one line that is not too long, each of them made shorter by
/// itself: the title of an issue comes after its text, which can be long.
fn in_short(args: &serde_json::Map<String, Value>) -> String {
    const MOST: usize = 120;
    let all = Value::from(args.clone()).to_string();
    if all.chars().count() <= MOST {
        return all;
    }
    let each = (MOST / args.len().max(1)).max(20);
    let short = args.iter().map(|(name, value)| {
        let text = match value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        match text.chars().count() > each {
            true => (name.clone(), Value::from(line_of(&text, each))),
            false => (name.clone(), value.clone()),
        }
    });
    // There can be many of them.
    line_of(&Value::from_iter(short).to_string(), MOST * 2)
}

/// Whether `tool` is one of an MCP server.
fn is_of_a_server(tool: &str) -> bool {
    tool.starts_with(crate::mcp::PREFIX)
}

/// `text` in one line that is not too long.
fn one_line(text: &str) -> String {
    line_of(text, 120)
}

fn line_of(text: &str, most: usize) -> String {
    let mut line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = line.char_indices().nth(most) {
        line.truncate(end);
        line.push('…');
    }
    line
}

/// What the model reads in place of the result `text`.
fn placeholder(tool: &str, input: &Value, text: &str) -> String {
    let lines = |n: usize| format!("{n} {}", if n == 1 { "line" } else { "lines" });
    let size = match (tool, FilePart::of(text)) {
        ("read_file", Some(p)) if p.is_all() => lines(p.total),
        ("read_file", Some(p)) => format!("lines {} to {}", p.first, p.last),
        ("run_command", _) => {
            let (how, output) = text.split_once('\n').unwrap_or((text, ""));
            // `exit code 1`, or that it took too long.
            let how: String = how.chars().take(60).collect();
            format!("{how}, {}", lines(output.lines().count()))
        }
        _ => lines(text.lines().count()),
    };
    let again = match (tool, run_of(text)) {
        ("read_file" | "list_dir" | "read_output", _) => " Read it again if you need it.".into(),
        ("search_code", _) => " Search again if you need it.".into(),
        (_, Some(run)) => format!(" All of it: read_output with run {run:?}."),
        ("fetch_url", _) => " Fetch it again if you need it.".into(),
        // Another run can do something else.
        _ => String::new(),
    };
    format!("{LEFT_OUT}{}, {size}.{again}]", about(tool, input))
}

/// How a result says where all of it is.
pub(crate) const WHOLE: &str = "read_output with run ";

/// The run that has all of a result, when TermOS says so: in brackets, on one
/// of its last lines.
pub(crate) fn run_of(text: &str) -> Option<&str> {
    let ends = text.lines().rev().take(2);
    let mut notes = ends.filter(|l| l.starts_with('[') && l.ends_with(']'));
    let id = notes.find_map(|l| l.split_once(WHOLE))?.1;
    let id = id.strip_prefix('"')?.split('"').next()?;
    let is_id = !id.is_empty() && id.len() <= 16 && id.chars().all(|c| c.is_ascii_alphanumeric());
    is_id.then_some(id)
}

/// Which lines of a file a result of `read_file` has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FilePart {
    pub(crate) first: usize,
    pub(crate) last: usize,
    pub(crate) total: usize,
}

impl FilePart {
    fn is_all(self) -> bool {
        self.first == 1 && self.last == self.total
    }

    /// The line after the text that says it. Nothing when it is all there.
    pub(crate) fn note(self) -> String {
        if self.is_all() {
            return String::new();
        }
        let Self { first, last, total } = self;
        let on = if last < total {
            format!("; go on with offset {}", last + 1)
        } else {
            String::new()
        };
        format!("[lines {first}-{last} of {total}{on}]\n")
    }

    /// Of a result as `read_file` writes it: each line with its number, and
    /// the note.
    fn of(text: &str) -> Option<Self> {
        let text = text
            .strip_suffix(termos_core::for_models::NOTE)
            .unwrap_or(text);
        let number = |l: &str| l.split_once('\t')?.0.parse::<usize>().ok();
        let mut lines = text.lines();
        let first = number(lines.next()?)?;
        let end = text.lines().next_back()?;
        let noted = || {
            let (range, rest) = end.strip_prefix("[lines ")?.split_once(" of ")?;
            let digits = rest.split(|c: char| !c.is_ascii_digit()).next()?;
            Some((range.split_once('-')?.1.parse().ok()?, digits.parse().ok()?))
        };
        let (last, total) = match noted() {
            Some(n) => n,
            None => number(end).map(|n| (n, n))?,
        };
        Some(Self { first, last, total })
    }
}

/// Rows of a file, `(number, text)`, as many as fit into `most` bytes, but a
/// part of the first at least.
pub(crate) fn file_rows<'a>(
    rows: impl Iterator<Item = (usize, &'a str)>,
    total: usize,
    most: usize,
) -> String {
    // For the note.
    let most = most.saturating_sub(80);
    let mut out = String::new();
    let mut part = FilePart {
        first: 0,
        last: 0,
        total,
    };
    for (n, row) in rows {
        let line = format!("{n}\t{row}\n");
        if out.len() + line.len() <= most {
            out.push_str(&line);
        } else if out.is_empty() {
            out.push_str(start_of(&line, most).trim_end());
            out.push_str("… [line cut: there is no more room]\n");
        } else {
            break;
        }
        if part.first == 0 {
            part.first = n;
        }
        part.last = n;
    }
    out.push_str(&part.note());
    out
}

/// A result of `read_file` in fewer bytes.
pub(crate) fn less_of_a_file(text: &str, most: usize) -> Option<String> {
    let part = FilePart::of(text)?;
    let rows = text.lines().filter_map(|l| {
        let (n, row) = l.split_once('\t')?;
        Some((n.parse().ok()?, row))
    });
    Some(file_rows(rows, part.total, most))
}

/// At most `most` bytes of the start of `text`, up to the end of a line where
/// one is near.
pub(crate) fn start_of(text: &str, most: usize) -> &str {
    if text.len() <= most {
        return text;
    }
    let mut end = most;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    match text[..end].rfind('\n') {
        Some(line) if line >= end / 2 => &text[..=line],
        _ => &text[..end],
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::provider::{StopReason, Usage};

    fn call(id: &str, name: &str, input: Value) -> Block {
        Block::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
        }
    }

    fn result(id: &str, content: impl Into<String>) -> Block {
        Block::ToolResult {
            tool_use_id: id.into(),
            content: content.into(),
            is_error: false,
        }
    }

    fn said(role: Role, content: Vec<Block>) -> Message {
        Message { role, content }
    }

    /// What a provider of this kind takes back.
    fn own(kind: ProviderKind) -> Option<&'static str> {
        use ProviderKind::{Anthropic, Kimi};
        matches!(kind, Anthropic | Kimi).then_some(kind.name())
    }

    fn talk(kind: ProviderKind, messages: Vec<Message>) -> Talk {
        Talk::new(kind, own(kind), 300, messages, Kept::default())
    }

    /// Every result that is sent, in its order.
    fn results(t: &Talk) -> Vec<String> {
        let blocks = t.sent().into_iter().flat_map(|m| m.content);
        let results = blocks.filter_map(|b| match b {
            Block::ToolResult { content, .. } => Some(content),
            _ => None,
        });
        results.collect()
    }

    fn unanswered_calls(sent: &[Message]) -> Vec<String> {
        let mut open = Vec::new();
        for w in sent.windows(2) {
            open.extend(unanswered(&w[0], &w[1].content));
        }
        open.extend(sent.last().map(|m| unanswered(m, &[])).unwrap_or_default());
        open.into_iter().map(str::to_owned).collect()
    }

    /// Reads `n` files of 3,000 bytes, one a round.
    fn rounds(n: usize) -> Vec<Message> {
        let mut all = vec![Message::user_text("read them")];
        for i in 0..n {
            // The ids of calls can repeat.
            let path = format!("f{i}.txt");
            all.push(said(
                Role::Assistant,
                vec![call("c", "read_file", json!({ "path": path }))],
            ));
            let text: String = (1..=100).map(|l| format!("{l}\t{:027}\n", i)).collect();
            all.push(said(Role::User, vec![result("c", text)]));
        }
        all
    }

    #[test]
    fn a_share_is_a_quarter_and_a_round_half() {
        let first = |window, calls| Share::new(window, RATE, Share::LEAST).next(calls);
        // 3 bytes a token.
        assert_eq!(first(Some(32_768), 1), 24_576);
        assert_eq!(first(Some(32_768), 2), 24_576);
        assert_eq!(first(Some(32_768), 4), 12_288);
        assert_eq!(first(Some(4096), 1), 3072);
        assert_eq!(first(Some(4096), 9), 2048);
        assert_eq!(first(Some(100), 1), 2048);
        assert!(first(None, 100) > 1 << 30);
        assert_eq!(first(Some(u64::MAX), 1), usize::MAX / 4);

        // What is not used is there for the others, and no more than half in
        // all, but for a few words each.
        let mut s = Share::new(Some(32_768), RATE, Share::LEAST);
        s.took(100);
        assert_eq!(s.next(3), 49_052 / 3);
        let mut s = Share::new(Some(4096), RATE, Share::LEAST);
        let mut all = 0;
        for left in (1..=10).rev() {
            let got = s.next(left);
            s.took(got);
            all += got;
        }
        assert_eq!(all, 6144 + 7 * 300);
        let mut s = Share::new(None, RATE, Share::LEAST);
        s.took(1 << 40);
        assert_eq!(s.next(1), usize::MAX);
    }

    #[test]
    fn the_oldest_results_go_first_and_stay_gone() {
        let mut t = talk(ProviderKind::Local, rounds(10));
        let before = results(&t);
        let long = t.length();
        assert_eq!(t.leave_out(long), 0, "it is short enough");
        let gone = t.leave_out(long / 2);
        assert!((5..=6).contains(&gone), "{gone}");
        assert!(t.length() <= long / 2 && t.length() > long / 3);
        let after = results(&t);
        assert_eq!(after[gone..], before[gone..]);
        assert_eq!(
            after[0],
            "[Left out by TermOS to save room: read_file f0.txt, 100 lines. Read it again if you \
             need it.]"
        );
        // Only the results: all else is as it was, and all of it is kept.
        let (sent, whole) = (t.sent(), rounds(10));
        assert_eq!(t.messages, whole);
        let others = |m: &[Message]| {
            let mut m = m.to_vec();
            for b in m.iter_mut().flat_map(|m| &mut m.content) {
                if let Block::ToolResult { content, .. } = b {
                    content.clear();
                }
            }
            m
        };
        assert_eq!(others(&sent), others(&whole));

        // Later more go, and what stands for the first ones is the same.
        let words = after[..gone].to_vec();
        assert!(t.leave_out(0) > 0);
        let last = results(&t);
        assert_eq!(last[..gone], words);
        assert_eq!(last.last(), before.last(), "not read yet");
        assert!(last[..9].iter().all(|r| r.starts_with(LEFT_OUT)));
        assert_eq!(t.leave_out(0), 0);
        // The same after it was saved.
        let again = Talk::new(ProviderKind::Local, None, 300, t.messages.clone(), t.kept());
        assert_eq!(again.sent(), t.sent());
        assert_eq!(again.length(), t.length());
    }

    /// What the provider counted goes before any estimate.
    #[test]
    fn the_length_is_what_was_counted_and_what_came_since() {
        let mut t = talk(ProviderKind::Local, rounds(2));
        let est = t.length();
        assert!((2100..2300).contains(&est), "a third of the bytes: {est}");
        let usage = Usage {
            input: 1000,
            output: 400,
            cache_read: 500,
            cache_write: 0,
        };
        let words = Block::Text {
            text: "x".repeat(300),
        };
        let reply = |content| Reply::new(content, StopReason::EndTurn, usage);
        assert!(t.answered(&reply(vec![words.clone()])));
        assert_eq!(t.length(), 1900);
        t.messages.push(Message::user_text("x".repeat(284)));
        assert_eq!(t.length(), 2000);

        // Reasoning that is not sent again takes no room.
        let thought = Block::Opaque {
            provider: "local".into(),
            raw: json!({"reasoning_content": "x".repeat(1200)}),
            shown: None,
        };
        assert!(t.answered(&reply(vec![thought.clone(), words])));
        assert_eq!(t.length(), 1600);
        // Alone it is no answer.
        assert!(!t.answered(&reply(vec![thought])));
        assert_eq!((t.messages.len(), t.length()), (8, 1500));

        // What is added to a message that had no answer counts, too.
        let mut u = talk(ProviderKind::Local, rounds(1));
        u.was_too_long(Some(1000), None);
        u.turn_begins(Message::user_text("x".repeat(300)).content);
        assert_eq!((u.messages.len(), u.length()), (3, 1100));

        // What goes is counted as the provider counted it: 1,500 for all.
        assert_eq!(t.leave_out(0), 2);
        assert!((150..450).contains(&t.length()), "{}", t.length());
    }

    /// Numbers and base64 have many more tokens than code: what the provider
    /// counted last tells, and only that.
    #[test]
    fn how_dense_the_last_results_were_is_learned() {
        let mut t = talk(ProviderKind::Local, rounds(1));
        let answer = |t: &mut Talk, read: u64| {
            let usage = Usage {
                input: read,
                ..Usage::default()
            };
            let of = call("c", "read_file", json!({}));
            t.answered(&Reply::new(vec![of], StopReason::ToolUse, usage));
        };
        let more = |t: &mut Talk, bytes: usize| {
            let text = "x".repeat(bytes - MESSAGE - 1);
            t.messages.push(said(Role::User, vec![result("c", text)]));
        };
        let room = |t: &Talk| t.share(Some(30_000)).next(1);
        // Of the first request nobody knows what weighs how much.
        answer(&mut t, 5000);
        assert_eq!(room(&t), 22_500);
        more(&mut t, 3000);
        assert_eq!((t.length(), t.length_of_plain_text()), (6000, 6000));
        answer(&mut t, 8000);
        assert_eq!(room(&t), 7500, "a token a byte");
        more(&mut t, 3000);
        assert_eq!((t.length(), t.length_of_plain_text()), (11_000, 9000));
        // A few words tell nothing, code does.
        answer(&mut t, 8750);
        assert_eq!(room(&t), 22_500);
        more(&mut t, 600);
        answer(&mut t, 9750);
        assert_eq!(room(&t), 22_500);
        // A refusal tells, too, but not after something was left out: from
        // there on it is an estimate.
        more(&mut t, 3000);
        assert!(t.leave_out(0) > 0);
        t.was_too_long(Some(12_750), None);
        assert_eq!(room(&t), 22_500);
        answer(&mut t, 5000);
        more(&mut t, 2000);
        t.was_too_long(Some(7000), Some(6000));
        assert_eq!((room(&t), t.length()), (7500, 7000));
    }

    /// The items of the Responses API have the text and the calls in them,
    /// and only they are sent; another API gets the text and the calls.
    #[test]
    fn what_stands_there_twice_is_counted_once() {
        let words = "word ".repeat(1000);
        let raw = json!({"type": "message", "content": [{"type": "output_text", "text": words}]});
        let opaque = Block::Opaque {
            provider: "openai-responses".into(),
            shown: None,
            raw,
        };
        let messages = vec![
            Message::user_text("hi"),
            said(Role::Assistant, vec![opaque, Block::Text { text: words }]),
        ];
        let with = |own| {
            let kind = ProviderKind::Openai;
            Talk::new(kind, own, 0, messages.clone(), Kept::default()).new_bytes()
        };
        let (responses, chat) = (with(Some("openai-responses")), with(None));
        assert!((5000..5200).contains(&chat), "{chat}");
        assert!((chat..5300).contains(&responses), "{responses}");
    }

    #[test]
    fn a_skill_and_what_is_short_stay() {
        let long = "word ".repeat(600);
        let mut t = talk(
            ProviderKind::Openai,
            vec![
                Message::user_text(long.clone()),
                said(
                    Role::Assistant,
                    vec![
                        call("a", "skill", json!({"name": "deploy"})),
                        call("b", "list_dir", json!({})),
                        call("c", "run_command", json!({"command": "cargo\n  test"})),
                        call("d", "run_command", json!({"command": "make"})),
                        call("e", "mcp__web__get", json!({})),
                    ],
                ),
                said(
                    Role::User,
                    vec![
                        result("a", long.clone()),
                        result("b", "src/"),
                        result("c", format!("exit code 101\n{long}\n{long}")),
                        result(
                            "d",
                            format!(
                                "exit code 0\n{long}\n[the whole output, 900 lines: read_output with run \"abcd2345\"]"
                            ),
                        ),
                        result("e", format!("{LEFT_OUT}{long}")),
                    ],
                ),
                said(Role::Assistant, vec![Block::Text { text: long.clone() }]),
                Message::user_text("Go on"),
            ],
        );
        assert_eq!(t.leave_out(0), 3);
        assert_eq!(
            results(&t),
            [
                long,
                "src/".into(),
                "[Left out by TermOS to save room: run_command cargo test, exit code 101, 2 lines.]"
                    .into(),
                "[Left out by TermOS to save room: run_command make, exit code 0, 2 lines. All of \
                 it: read_output with run \"abcd2345\".]"
                    .into(),
                "[Left out by TermOS to save room: mcp__web__get, 1 line.]".into(),
            ]
        );
    }

    /// The window was known only after the tools had run.
    #[test]
    fn unread_results_are_cut_and_can_still_go_later() {
        let mut messages = rounds(3);
        // Two calls in the last round, and the user said something since.
        messages[5]
            .content
            .push(call("d", "read_file", json!({"path": "g"})));
        let text: String = (1..=1000).map(|l| format!("{l}\t{l:030}\n")).collect();
        messages[6].content.push(result("d", text.clone()));
        messages[6].content.push(Block::Text {
            text: "And?".into(),
        });
        let mut t = talk(ProviderKind::Local, messages.clone());
        let mut asked = Vec::new();
        let mut cut = |tool: &str, input: &Value, text: &str, room: usize| {
            asked.push((tool.to_owned(), input["path"].clone(), room));
            less_of_a_file(text, room).expect("a file")
        };
        let before = t.length();
        assert_eq!(t.cut_unread(16_384, &mut cut), 1);
        // The first fits as it is, and what it leaves is there for the other,
        // which gets a quarter all the same.
        assert_eq!(asked, [("read_file".into(), json!("g"), 12_288)]);
        assert!(t.length() < before - 6000);
        let sent = results(&t);
        assert_eq!(
            sent[..3],
            results(&talk(ProviderKind::Local, messages))[..3]
        );
        assert!(sent[3].len() <= 12_288 && sent[3].contains("; go on with offset "));
        // It is only a part that goes when it is old.
        t.messages.push(said(
            Role::Assistant,
            vec![Block::Text { text: "So.".into() }],
        ));
        t.messages.push(Message::user_text("Go on"));
        assert_eq!(t.leave_out(0), 4);
        let last = results(&t).pop().expect("one");
        assert!(
            last.starts_with(&format!("{LEFT_OUT}read_file g, lines 1 to 3")),
            "{last}"
        );
        assert_eq!(t.kept().shortened.len(), 4);
        let Block::ToolResult { content, .. } = &t.messages[6].content[1] else {
            panic!("a result")
        };
        assert_eq!(*content, text, "all of it is kept");
    }

    #[test]
    fn what_stands_for_a_result_says_how_to_get_it_back() {
        let long = "x".repeat(200);
        let of = |tool: &str, input: Value, text: &str| placeholder(tool, &input, text);
        let part = "481\tfn a() {\n482\t}\n[lines 481-482 of 900; go on with offset 483]\n";
        for (tool, input, text, says) in [
            (
                "read_file",
                json!({"path": "src/x.rs", "offset": 481}),
                part,
                "read_file src/x.rs, lines 481 to 482. Read it again if you need it.",
            ),
            (
                "search_code",
                json!({"pattern": "a b", "path": "src"}),
                "one",
                "search_code \"a b\" in src, 1 line. Search again if you need it.",
            ),
            (
                "fetch_url",
                json!({"url": "https://docs.example/"}),
                "HTTP 200\nhi",
                "fetch_url https://docs.example/, 2 lines. Fetch it again if you need it.",
            ),
            (
                "mcp__db__query",
                json!({"sql": "select"}),
                "a\nb",
                "mcp__db__query, 2 lines.",
            ),
            (
                "read_output",
                json!({"run": "abc"}),
                "a",
                "read_output run \"abc\", 1 line. Read it again if you need it.",
            ),
        ] {
            assert_eq!(of(tool, input, text), format!("{LEFT_OUT}{says}]"));
        }
        let cut = of("run_command", json!({ "command": long }), "exit code 0");
        assert!(cut.contains(&format!("{}…,", &long[..120])), "{cut}");
        // What a page says is not what TermOS says, which stands at the end.
        let page = "HTTP 200\nread_output with run \"abcd2345\" reads it\nbye";
        let of_it = of("mcp__web__get", json!({}), page);
        assert!(!of_it.contains("abcd2345"), "{of_it}");
        // Not a run, whatever a program prints.
        for not in ["\"../x\"", "\"\"", "x", "\"abcdefghijklmnopq\""] {
            assert_eq!(run_of(&format!("see read_output with run {not}")), None);
        }
    }

    /// Thinking that no longer fits what is before it goes: at once when the
    /// user has just said something, else when the round is over.
    #[test]
    fn stale_thinking_goes_when_it_may() {
        let thought = |n: usize| Block::Opaque {
            provider: "anthropic".into(),
            raw: json!({"type": "thinking", "thinking": "", "signature": n.to_string()}),
            shown: None,
        };
        let mut messages = rounds(4);
        for (n, m) in messages.iter_mut().enumerate() {
            if m.role == Role::Assistant {
                m.content.insert(0, thought(n));
            }
        }
        let thinks = |t: &Talk| {
            let blocks = t.sent().into_iter().flat_map(|m| m.content);
            blocks.filter(is_thinking).count()
        };
        let mut t = talk(ProviderKind::Anthropic, messages.clone());
        assert!(t.leave_out(0) > 0);
        // The model needs what it thought in this round.
        assert_eq!((thinks(&t), t.drop_thinking()), (4, true));
        assert_eq!(t.kept().thinking_from, 9);
        let mut by_hand = Talk::new(
            ProviderKind::Anthropic,
            own(ProviderKind::Anthropic),
            0,
            messages.clone(),
            t.kept(),
        );
        assert_eq!(thinks(&by_hand), 0, "opened again, it begins a turn");
        assert!(!by_hand.leave_out_thinking());
        assert!(t.leave_out_thinking());
        assert_eq!((thinks(&t), t.drop_thinking()), (0, false));

        let mut t = talk(ProviderKind::Anthropic, messages.clone());
        assert!(t.leave_out(0) > 0);
        t.messages.push(said(
            Role::Assistant,
            vec![thought(9), Block::Text { text: "So.".into() }],
        ));
        t.turn_begins(Message::user_text("And?").content);
        assert_eq!((thinks(&t), t.drop_thinking()), (1, false), "the new one");

        messages.push(said(
            Role::Assistant,
            vec![Block::Text { text: "So.".into() }],
        ));
        messages.push(Message::user_text("And?"));
        let mut t = talk(ProviderKind::Anthropic, messages.clone());
        assert!(t.leave_out(0) > 0);
        assert_eq!((thinks(&t), t.drop_thinking()), (0, false));
        // Nobody else checks it.
        let mut t = talk(ProviderKind::Kimi, messages);
        assert!(t.leave_out(0) > 0);
        assert!(!t.drop_thinking() && t.kept().thinking_from == 0);
    }

    proptest! {
        /// Whoever follows the offsets reads all of a file, however small the
        /// room is, and a part made smaller later is a part, too.
        #[test]
        fn a_file_is_read_in_parts(
            lines in prop::collection::vec("[a-zä\\t ]{0,60}", 1..80),
            most in 100usize..2000,
        ) {
            let rows = |from: usize| (from..).zip(lines[from - 1..].iter().map(String::as_str));
            let whole = file_rows(rows(1), lines.len(), usize::MAX);
            prop_assert_eq!(whole.lines().count(), lines.len());
            let mut read: Vec<String> = Vec::new();
            let mut from = 1;
            loop {
                let part = file_rows(rows(from), lines.len(), most);
                prop_assert!(part.len() <= most.max(300), "{}", part.len());
                let is = FilePart::of(&part).expect("a part");
                prop_assert_eq!((is.first, is.total), (from, lines.len()));
                let rows = part.lines().filter(|l| l.contains('\t'));
                read.extend(rows.map(|l| l.split_once('\t').expect("a row").1.to_owned()));
                if from == 1 {
                    prop_assert_eq!(&less_of_a_file(&whole, most), &Some(part));
                }
                if is.last == is.total {
                    break;
                }
                from = is.last + 1;
            }
            for (got, is) in read.iter().zip(&lines) {
                let whole = got == is;
                prop_assert!(whole || got.ends_with("there is no more room]"), "{got:?}");
            }
            prop_assert_eq!(read.len(), lines.len());
        }

        /// Whatever happens to a conversation, a provider takes it: refusals,
        /// cancelled calls, empty answers, TermOS ending in the middle, a
        /// conversation opened again. And what was once sent is sent again.
        #[test]
        fn it_can_always_be_sent(
            anthropic in any::<bool>(),
            steps in proptest::collection::vec((0u8..12, 0usize..5, 0usize..9000), 1..60),
        ) {
            let kind = if anthropic { ProviderKind::Anthropic } else { ProviderKind::Kimi };
            let mut t = talk(kind, Vec::new());
            t.turn_begins(Message::user_text("begin").content);
            let mut n = 0;
            // What Anthropic binds each piece of thinking to.
            let bare = |m: &[Message]| -> Vec<Message> {
                let mut m = m.to_vec();
                m.iter_mut().for_each(|m| m.content.retain(|b| !is_thinking(b)));
                m
            };
            let mut bound = BTreeMap::new();
            for (what, some, size) in steps {
                let before = t.sent();
                let (whole, was_left) = (t.messages.clone(), t.kept().shortened);
                let mut rewritten = false;
                match what {
                    0 | 1 => t.turn_begins(Message::user_text(format!("say {n}")).content),
                    2..=5 => {
                        // An answer, only after what somebody said.
                        if t.messages.last().is_some_and(|m| m.role == Role::Assistant) {
                            continue;
                        }
                        n += 1;
                        bound.insert(n.to_string(), bare(&t.sent()));
                        let raw = if anthropic {
                            json!({"type": "thinking", "thinking": "", "signature": n.to_string()})
                        } else {
                            json!({"reasoning_content": "hm"})
                        };
                        let mut content = vec![Block::Opaque {
                            provider: kind.name().into(), raw, shown: None,
                        }];
                        let words = if size % 3 == 0 { " " } else { "words" };
                        content.push(Block::Text { text: words.into() });
                        content.extend((0..some).map(|c| call(
                            &format!("c{n}-{c}"), "read_file", json!({"path": "f"}),
                        )));
                        let usage = Usage { input: 100 + size as u64, output: 9, ..Usage::default() };
                        t.answered(&Reply::new(content, StopReason::EndTurn, usage));
                        // TermOS ends here now and then, before the results.
                        if some > 0 && size % 7 > 0 {
                            let of = |c| result(&format!("c{n}-{c}"), format!("1\t{}\n", "x".repeat(size)));
                            t.messages.push(said(Role::User, (0..some).map(of).collect()));
                        }
                    }
                    6 => { rewritten = t.leave_out(size as u64) > 0; }
                    7 => {
                        t.was_too_long((some > 2).then_some(size as u64), Some(2000));
                        let mut cut = |_: &str, _: &Value, text: &str, room: usize| {
                            less_of_a_file(text, room).expect("a file")
                        };
                        rewritten = t.cut_unread(size as u64, &mut cut) > 0;
                    }
                    8 => { rewritten = t.leave_out_thinking(); }
                    10 => {
                        // At any place where one may end.
                        let clears = anthropic && size % 2 == 0;
                        let most = t.length_until(t.messages.len(), 9000, clears) * size as u64 / 9000;
                        if let Some(to) = t.cut(size as u64, clears, (some > 1).then_some(most)) {
                            let new = Summary {
                                to,
                                text: if some == 0 { String::new() } else { format!("Goal: {n}") },
                                record: t.record(to, 9000),
                                whole: some == 4,
                                made: t.messages.len(),
                                ..Summary::default()
                            };
                            let is = t.messages[to - 1].clone();
                            let asks = t.asked_for_summary(to, "notes".into());
                            prop_assert_eq!(unanswered_calls(&asks), Vec::<String>::new());
                            prop_assert!(asks.last().is_some_and(|m| m.role == Role::User
                                && m.content.len() > is.content.len()));
                            t.summarised(new);
                            rewritten = true;
                        }
                    }
                    11 => {
                        let had = t.takes_back();
                        prop_assert_eq!(t.take_back(), had);
                        if t.messages.is_empty() {
                            t.turn_begins(Message::user_text("again").content);
                        }
                        if had {
                            continue;
                        }
                    }
                    _ => t = Talk::new(kind, own(kind), 300, t.messages.clone(), t.kept()),
                }
                prop_assert_eq!(&t.messages[..whole.len().min(t.messages.len())][..whole.len() - 1],
                    &whole[..whole.len() - 1], "nothing that was said changes");
                // What stands for a result that is gone stays the same.
                let now_left = t.kept().shortened;
                for l in was_left.iter().filter(|l| l.instead.starts_with(LEFT_OUT)) {
                    prop_assert!(now_left.contains(l));
                }
                let now = t.sent();
                let dropped = |m: &[Message]| {
                    m.iter().flat_map(|m| &m.content).filter(|b| is_thinking(b)).count()
                };
                // A new turn leaves out what became stale in the one before.
                if !rewritten && dropped(&now) >= dropped(&before) && now.len() >= before.len() {
                    let last = before.len() - 1;
                    prop_assert_eq!(&now[..last], &before[..last]);
                    prop_assert!(now[last].content.starts_with(&before[last].content)
                        || !unanswered_calls(&before).is_empty());
                }
                if now.last().is_none_or(|m| m.role == Role::Assistant) {
                    continue;
                }
                prop_assert_eq!(unanswered_calls(&now), Vec::<String>::new());
                for (i, m) in now.iter().enumerate() {
                    let role = if i % 2 == 0 { Role::User } else { Role::Assistant };
                    prop_assert_eq!(m.role, role, "they take turns");
                    prop_assert!(m.content.iter().any(|b| !is_thinking(b)));
                    prop_assert!(!anthropic || !m.content.iter().any(is_blank));
                    // Results stand first.
                    let is_result = |b: &Block| matches!(b, Block::ToolResult { .. });
                    prop_assert!(m.content.iter().skip_while(|b| is_result(b)).all(|b| !is_result(b)));
                }
                // None of the thinking is bound to something else, unless the
                // provider is asked to drop it.
                for (i, m) in now.iter().enumerate().filter(|_| !t.drop_thinking()) {
                    for b in m.content.iter().filter(|b| is_thinking(b)) {
                        let Block::Opaque { raw, .. } = b else { continue };
                        let is = raw["signature"].as_str().expect("a signature");
                        prop_assert_eq!(&bound[is], &bare(&now[..i]));
                    }
                }
                // No thinking is missing between others.
                let signed = |m: &[Message]| -> Vec<Block> {
                    m.iter().flat_map(|m| m.content.clone()).filter(is_thinking).collect()
                };
                let answers: Vec<Message> = t.messages.iter()
                    .filter(|m| says_something(&m.content)).cloned().collect();
                prop_assert!(signed(&answers).ends_with(&signed(&now)));
                // Every word of the user is there, once.
                let said: String = t.messages.iter().filter(|m| m.role == Role::User)
                    .map(Message::text).collect();
                let sent: String = now.iter().filter(|m| m.role == Role::User)
                    .map(Message::text_to_send).collect();
                for n in 0..=n {
                    let word = format!("say {n}");
                    let ends = |t: &str| t.split(&word).skip(1)
                        .filter(|r| !r.starts_with(|c: char| c.is_ascii_digit())).count();
                    prop_assert_eq!(ends(&said), ends(&sent), "{}", word);
                }
            }
        }

        /// Results are text from anywhere.
        #[test]
        fn no_text_is_too_strange(text in "(?s).{0,400}", room in 0usize..300, n in any::<usize>()) {
            for text in [text.clone(), format!("{n}\t{text}\n[lines {n}-{n} of {n}")] {
                let _ = less_of_a_file(&text, room);
                prop_assert!(start_of(&text, room).len() <= room);
                for tool in ["read_file", "run_command", "x"] {
                    placeholder(tool, &json!({ "command": text }), &text);
                }
            }
        }
    }

    /// A result with TermOS's note at its end is still a part of a file.
    #[test]
    fn a_part_of_a_file_is_known_with_a_note_after_it() {
        let rows = (3..=5).map(|n| (n, "x"));
        let text = file_rows(rows, 9, usize::MAX) + termos_core::for_models::NOTE;
        let part = FilePart::of(&text).expect("a part");
        assert_eq!((part.first, part.last, part.total), (3, 5, 9));
    }
}
