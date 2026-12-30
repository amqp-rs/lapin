use crate::{
    Connection, Error, PromiseResolver,
    channel::Reply,
    connection_step::ConnectionStep,
    internal_rpc::InternalRPCHandle,
    promise::Cancelable,
    types::{ChannelId, FrameSize},
};
use amq_protocol::{
    frame::{AMQPFrame, ProtocolVersion},
    protocol::{AMQPClass, basic::AMQPMethod},
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    ops::Deref,
    sync::{Arc, Mutex, MutexGuard},
};
use tracing::trace;

pub(crate) struct ExpectedReply(
    pub(crate) Reply,
    pub(crate) Box<dyn Cancelable + Send + Sync>,
);

impl fmt::Debug for ExpectedReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ExpectedReply").field(&self.0).finish()
    }
}

#[derive(Clone, Default)]
pub(crate) struct Frames(Arc<Mutex<Inner>>);

impl Frames {
    pub(crate) fn push(
        &self,
        channel_id: ChannelId,
        frame: AMQPFrame,
        canceler: Box<dyn Cancelable + Send + Sync>,
        expected_reply: Option<ExpectedReply>,
        resolver: Option<PromiseResolver<()>>,
    ) {
        self.lock_inner()
            .push(channel_id, frame, canceler, expected_reply, resolver);
    }

    pub(crate) fn push_frames(
        &self,
        channel_id: ChannelId,
        frames: Vec<AMQPFrame>,
        resolver: PromiseResolver<()>,
    ) {
        self.lock_inner().push_frames(channel_id, frames, resolver);
    }

    pub(crate) fn retry(&self, frame: FrameEntry) {
        self.lock_inner().retry_frames.push_back(frame);
    }

    pub(crate) fn pop(&self) -> Option<FrameEntry> {
        self.lock_inner().pop()
    }

    pub(crate) fn has_ready(&self) -> bool {
        self.lock_inner().has_ready()
    }

    pub(crate) fn set_flow(&self, channel_id: ChannelId, active: bool) {
        self.lock_inner().set_flow(channel_id, active);
    }

    pub(crate) fn find_connection_step(&self, channel_id: ChannelId) -> Option<ConnectionStep> {
        match self.find_expected_reply(channel_id, |reply| {
            matches!(&reply.0, Reply::ConnectionStep(..))
        }) {
            Some(Reply::ConnectionStep(step)) => Some(step),
            _ => None,
        }
    }

    pub(crate) fn connection_resolver(
        &self,
        channel_id: ChannelId,
    ) -> Option<PromiseResolver<Connection>> {
        let resolver = self
            .find_connection_step(channel_id)
            .map(ConnectionStep::into_connection_resolver);
        // We carry the Connection here to drop the lock() above before dropping the Connection
        resolver.map(|(resolver, _connection)| resolver)
    }

    pub(crate) fn clear_connection_steps(&self, error: &Error) {
        // Each call to connection_resolver() removes one step from expected_replies[0],
        // so this loop always terminates.
        while let Some(resolver) = self.connection_resolver(0) {
            resolver.reject(error.clone());
        }
    }

    pub(crate) fn retry_connection_header(&self) -> bool {
        let mut inner = self.lock_inner();
        let resolver = inner.expected_replies.get(&0).and_then(|replies| {
            replies.iter().find_map(|reply| match &reply.0 {
                Reply::ConnectionStep(ConnectionStep::ProtocolHeader(resolver, _)) => {
                    Some(resolver.clone())
                }
                _ => None,
            })
        });
        let Some(resolver) = resolver else {
            return false;
        };

        // Keep the expected reply and its original connection promise. The old
        // header may still be queued or partially written on the previous socket.
        inner
            .frames
            .retain(|frame| !matches!(frame.frame, AMQPFrame::ProtocolHeader(_)));
        inner
            .retry_frames
            .retain(|frame| !matches!(frame.frame, AMQPFrame::ProtocolHeader(_)));
        inner.retry_frames.push_front(FrameEntry::new(
            AMQPFrame::ProtocolHeader(ProtocolVersion::amqp_0_9_1()),
            FrameSending::new(Some(Box::new(resolver)), None),
        ));
        true
    }

    pub(crate) fn find_expected_reply<P: FnMut(&ExpectedReply) -> bool>(
        &self,
        channel_id: ChannelId,
        finder: P,
    ) -> Option<Reply> {
        self.lock_inner()
            .expected_replies
            .get_mut(&channel_id)
            .and_then(|replies| {
                replies
                    .iter()
                    .position(finder)
                    .and_then(|idx| replies.remove(idx))
            })
            .map(|t| t.0)
    }

    pub(crate) fn next_expected_close_ok_reply(
        &self,
        channel_id: ChannelId,
        error: Error,
    ) -> Option<Reply> {
        self.lock_inner()
            .next_expected_close_ok_reply(channel_id, error)
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.lock_inner().has_pending()
    }

    pub(crate) fn drop_pending(&self, error: Error, internal_rpc: &InternalRPCHandle) {
        self.lock_inner().drop_pending(error, internal_rpc);
    }

    pub(crate) fn take_expected_replies(
        &self,
        channel_id: ChannelId,
    ) -> Option<VecDeque<ExpectedReply>> {
        self.lock_inner().expected_replies.remove(&channel_id)
    }

    pub(crate) fn clear_expected_replies(&self, channel_id: ChannelId, error: Error) {
        if let Some(replies) = self.take_expected_replies(channel_id) {
            Self::cancel_expected_replies(replies, error)
        }
    }

    pub(crate) fn clear_all_expected_replies(&self, error: Error) {
        self.lock_inner().clear_all_expected_replies(error)
    }

    pub(crate) fn cancel_expected_replies(replies: VecDeque<ExpectedReply>, error: Error) {
        Inner::cancel_expected_replies(replies, error)
    }

    pub(crate) fn drop_frames_for_channel(&self, channel_id: ChannelId, error: Error) {
        self.lock_inner().drop_frames_for_channel(channel_id, error)
    }

    pub(crate) fn poison_channel(&self, channel_id: ChannelId, error: Error) {
        self.lock_inner().channels_poison.insert(channel_id, error);
    }

    pub(crate) fn poison(&self) -> Option<Error> {
        self.lock_inner().poison.clone()
    }

    pub(crate) fn drop_poison(&self) {
        let mut inner = self.lock_inner();
        inner.poison.take();
        // The transport it was owed on is gone.
        inner.close_ok_owed = false;
    }

    /// Record that the broker closed the connection and waits for a
    /// Connection.Close-Ok.
    pub(crate) fn owe_close_ok(&self) {
        self.lock_inner().close_ok_owed = true;
    }

    pub(crate) fn take_close_ok_owed(&self) -> bool {
        std::mem::take(&mut self.lock_inner().close_ok_owed)
    }

    pub(crate) fn drop_channel_poison(&self, channel_id: ChannelId) {
        self.lock_inner().channels_poison.remove(&channel_id);
    }

    fn lock_inner(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub(crate) struct FrameEntry {
    frame: AMQPFrame,
    sending: FrameSending,
}

impl From<AMQPFrame> for FrameEntry {
    fn from(frame: AMQPFrame) -> Self {
        (frame, None).into()
    }
}

impl From<(AMQPFrame, Option<PromiseResolver<()>>)> for FrameEntry {
    fn from(entry: (AMQPFrame, Option<PromiseResolver<()>>)) -> Self {
        Self::new(entry.0, FrameSending::new(None, entry.1))
    }
}

impl Deref for FrameEntry {
    type Target = AMQPFrame;

    fn deref(&self) -> &Self::Target {
        &self.frame
    }
}

impl FrameEntry {
    fn new(frame: AMQPFrame, sending: FrameSending) -> Self {
        Self { frame, sending }
    }

    fn is_channel_flow_control(&self) -> bool {
        matches!(
            &self.frame,
            AMQPFrame::Method(
                _,
                AMQPClass::Channel(
                    amq_protocol::protocol::channel::AMQPMethod::Flow(_)
                        | amq_protocol::protocol::channel::AMQPMethod::FlowOk(_)
                )
            )
        )
    }

    pub(crate) fn reject(&self, error: Error) {
        self.sending.reject(error)
    }

    pub(crate) fn into_serialized_frame(
        self,
        sz: FrameSize,
    ) -> (ChannelId, FrameSize, FrameSending) {
        (self.frame.channel_id(), sz, self.sending)
    }
}

impl fmt::Display for FrameEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.frame.fmt(f)
    }
}

pub(crate) struct FrameSending {
    canceler: Option<Box<dyn Cancelable + Send + Sync>>,
    resolver: Option<PromiseResolver<()>>,
}

impl FrameSending {
    fn new(
        canceler: Option<Box<dyn Cancelable + Send + Sync>>,
        resolver: Option<PromiseResolver<()>>,
    ) -> Self {
        Self { canceler, resolver }
    }

    pub(crate) fn reject(&self, error: Error) {
        if let Some(resolver) = self.resolver.as_ref() {
            resolver.reject(error);
        } else if let Some(canceler) = self.canceler.as_ref() {
            canceler.cancel(error);
        }
    }

    pub(crate) fn resolve(&self) {
        if let Some(resolver) = self.resolver.as_ref() {
            resolver.resolve(());
        }
    }
}

#[derive(Default)]
struct Inner {
    /* Header frames must follow basic.publish frames directly, otherwise RabbitMQ-server send us an UNEXPECTED_FRAME */
    /* After sending the Header frame, we need to send the associated Body frames before anything else for the same reason */
    publish_frames: VecDeque<FrameEntry>,
    retry_frames: VecDeque<FrameEntry>,
    frames: VecDeque<FrameEntry>,
    deferred_frames: HashMap<ChannelId, VecDeque<FrameEntry>>,
    paused_channels: HashSet<ChannelId>,
    blocked_channels: HashSet<ChannelId>,
    expected_replies: HashMap<ChannelId, VecDeque<ExpectedReply>>,
    poison: Option<Error>,
    channels_poison: HashMap<ChannelId, Error>,
    /// Not a queued frame: it must neither be dropped with the queues nor keep
    /// the IO loop waiting for a write.
    close_ok_owed: bool,
}

impl fmt::Debug for Frames {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("Frames");
        if let Ok(inner) = self.0.try_lock() {
            debug.field("expected_replies", &inner.expected_replies);
        }
        debug.finish()
    }
}

impl Inner {
    fn push(
        &mut self,
        channel_id: ChannelId,
        frame: AMQPFrame,
        canceler: Box<dyn Cancelable + Send + Sync>,
        expected_reply: Option<ExpectedReply>,
        resolver: Option<PromiseResolver<()>>,
    ) {
        let sending = FrameSending::new(Some(canceler), resolver);
        if let Some(error) = self.check_poison(channel_id) {
            trace!(channel=%channel_id, "Discarding frame because of poisoning");
            if let Some(reply) = expected_reply {
                Self::cancel_expected_reply(reply, error.clone());
            }
            sending.reject(error);
            return;
        }

        let entry = FrameEntry::new(frame, sending);
        if self.blocked_channels.contains(&channel_id) && !entry.is_channel_flow_control() {
            self.deferred_frames
                .entry(channel_id)
                .or_default()
                .push_back(entry);
        } else {
            self.frames.push_back(entry);
        }
        if let Some(reply) = expected_reply {
            trace!(
                channel=%channel_id,
                "state is now waiting"
            );
            self.expected_replies
                .entry(channel_id)
                .or_default()
                .push_back(reply);
        }
    }

    fn push_frames(
        &mut self,
        channel_id: ChannelId,
        mut frames: Vec<AMQPFrame>,
        resolver: PromiseResolver<()>,
    ) {
        let last_frame = frames.pop();

        if let Some(error) = self.check_poison(channel_id) {
            trace!(channel=%channel_id, "Discarding frames because of poisoning");
            resolver.reject(error);
            return;
        }

        if self.paused_channels.contains(&channel_id) {
            self.blocked_channels.insert(channel_id);
        }
        let queue = if self.blocked_channels.contains(&channel_id) {
            self.deferred_frames.entry(channel_id).or_default()
        } else {
            &mut self.frames
        };
        for frame in frames {
            queue.push_back(frame.into());
        }

        if let Some(last_frame) = last_frame {
            queue.push_back((last_frame, Some(resolver)).into());
        } else {
            resolver.resolve(());
        }
    }

    fn check_poison(&self, channel_id: ChannelId) -> Option<Error> {
        self.channels_poison
            .get(&channel_id)
            .or(self.poison.as_ref())
            .cloned()
    }

    fn pop(&mut self) -> Option<FrameEntry> {
        while let Some(frame) = self.retry_frames.pop_front() {
            let channel = frame.channel_id();
            let is_publish = matches!(
                &*frame,
                AMQPFrame::Method(_, AMQPClass::Basic(AMQPMethod::Publish(_)))
            );
            if !frame.is_channel_flow_control()
                && (self.blocked_channels.contains(&channel)
                    || (is_publish && self.paused_channels.contains(&channel)))
            {
                self.defer_retry(frame, is_publish);
                continue;
            }
            return Some(frame);
        }
        if let Some(frame) = self.publish_frames.pop_front() {
            return Some(frame);
        }
        loop {
            let frame = self.frames.pop_front()?;
            let channel = frame.channel_id();
            let is_publish = matches!(
                &*frame,
                AMQPFrame::Method(_, AMQPClass::Basic(AMQPMethod::Publish(_)))
            );
            if !frame.is_channel_flow_control()
                && (self.blocked_channels.contains(&channel)
                    || (is_publish && self.paused_channels.contains(&channel)))
            {
                self.blocked_channels.insert(channel);
                self.deferred_frames
                    .entry(channel)
                    .or_default()
                    .push_back(frame);
                continue;
            }
            if is_publish {
                // Content frames must immediately follow their publish method.
                while self.frames.front().is_some_and(|next| {
                    matches!(&**next, AMQPFrame::Header(..) | AMQPFrame::Body(..))
                }) {
                    self.publish_frames.push_back(self.frames.pop_front()?);
                }
                return Some(frame);
            }
            return Some(frame);
        }
    }

    fn defer_retry(&mut self, frame: FrameEntry, is_publish: bool) {
        let channel = frame.channel_id();
        self.blocked_channels.insert(channel);
        let mut group = VecDeque::from([frame]);
        if is_publish {
            while self.publish_frames.front().is_some_and(|next| {
                next.channel_id() == channel
                    && matches!(&**next, AMQPFrame::Header(..) | AMQPFrame::Body(..))
            }) {
                group.push_back(self.publish_frames.pop_front().unwrap());
            }
        }
        if let Some(existing) = self.deferred_frames.get_mut(&channel) {
            group.append(existing);
        }
        self.deferred_frames.insert(channel, group);
    }

    fn set_flow(&mut self, channel: ChannelId, active: bool) {
        if active {
            self.paused_channels.remove(&channel);
            if let Some(mut restored) = self.deferred_frames.remove(&channel) {
                self.blocked_channels.remove(&channel);
                restored.append(&mut self.frames);
                self.frames = restored;
            }
        } else {
            self.paused_channels.insert(channel);
        }
    }

    fn next_ready_index(&self) -> Option<usize> {
        let mut newly_blocked = HashSet::new();
        for (index, frame) in self.frames.iter().enumerate() {
            if frame.is_channel_flow_control() {
                return Some(index);
            }
            let channel = frame.channel_id();
            if self.blocked_channels.contains(&channel) || newly_blocked.contains(&channel) {
                continue;
            }
            if matches!(
                &**frame,
                AMQPFrame::Method(_, AMQPClass::Basic(AMQPMethod::Publish(_)))
            ) && self.paused_channels.contains(&channel)
            {
                newly_blocked.insert(channel);
                continue;
            }
            return Some(index);
        }
        None
    }

    fn has_ready(&self) -> bool {
        !self.retry_frames.is_empty()
            || !self.publish_frames.is_empty()
            || self.next_ready_index().is_some()
    }

    fn has_pending(&self) -> bool {
        !(self.retry_frames.is_empty()
            && self.publish_frames.is_empty()
            && self.frames.is_empty()
            && self.deferred_frames.is_empty())
    }

    fn drop_pending(&mut self, error: Error, internal_rpc: &InternalRPCHandle) {
        Self::drop_pending_frames(&mut self.retry_frames, error.clone(), internal_rpc);
        Self::drop_pending_frames(&mut self.publish_frames, error.clone(), internal_rpc);
        Self::drop_pending_frames(&mut self.frames, error.clone(), internal_rpc);
        for frames in self.deferred_frames.values_mut() {
            Self::drop_pending_frames(frames, error.clone(), internal_rpc);
        }
        self.deferred_frames.clear();
        self.paused_channels.clear();
        self.blocked_channels.clear();
        self.clear_all_expected_replies(error.clone());
        self.poison = Some(error);
    }

    fn drop_pending_frames(
        frames: &mut VecDeque<FrameEntry>,
        error: Error,
        internal_rpc: &InternalRPCHandle,
    ) {
        for frame in std::mem::take(frames) {
            match frame.frame {
                AMQPFrame::Method(channel_id, AMQPClass::Basic(AMQPMethod::Cancel(cancel))) => {
                    internal_rpc.deregister_consumer(channel_id, cancel.consumer_tag);
                    frame.sending.resolve();
                }
                _ => frame.reject(error.clone()),
            }
        }
    }

    fn drop_frames_for_channel(&mut self, channel_id: ChannelId, error: Error) {
        Self::drop_pending_frames_for_channel(channel_id, &mut self.retry_frames, error.clone());
        Self::drop_pending_frames_for_channel(channel_id, &mut self.publish_frames, error.clone());
        Self::drop_pending_frames_for_channel(channel_id, &mut self.frames, error.clone());
        self.blocked_channels.remove(&channel_id);
        self.paused_channels.remove(&channel_id);
        if let Some(mut deferred) = self.deferred_frames.remove(&channel_id) {
            Self::drop_pending_frames_for_channel(channel_id, &mut deferred, error);
        }
    }

    fn drop_pending_frames_for_channel(
        channel_id: ChannelId,
        frames: &mut VecDeque<FrameEntry>,
        error: Error,
    ) {
        frames.retain(|frame| {
            if frame.channel_id() == channel_id {
                frame.reject(error.clone());
                false
            } else {
                true
            }
        })
    }

    fn next_expected_close_ok_reply(
        &mut self,
        channel_id: ChannelId,
        error: Error,
    ) -> Option<Reply> {
        let expected_replies = self.expected_replies.get_mut(&channel_id)?;
        while let Some(reply) = expected_replies.pop_front() {
            match &reply.0 {
                Reply::ChannelCloseOk(_) => return Some(reply.0),
                Reply::BasicCancelOk(resolver) => resolver.resolve(()), // Channel close means consumer is canceled automatically
                _ => reply.1.cancel(error.clone()),
            }
        }
        None
    }

    fn clear_all_expected_replies(&mut self, error: Error) {
        for (_, replies) in self.expected_replies.drain() {
            Self::cancel_expected_replies(replies, error.clone());
        }
    }

    fn cancel_expected_replies(replies: VecDeque<ExpectedReply>, error: Error) {
        for reply in replies {
            Self::cancel_expected_reply(reply, error.clone());
        }
    }

    fn cancel_expected_reply(reply: ExpectedReply, error: Error) {
        let ExpectedReply(reply, cancel) = reply;
        match reply {
            Reply::BasicCancelOk(resolver) => resolver.resolve(()),
            _ => cancel.cancel(error.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Promise, protocol::basic};

    fn publish(channel: ChannelId) -> (ChannelId, AMQPFrame) {
        (
            channel,
            AMQPFrame::Method(
                channel,
                AMQPClass::Basic(AMQPMethod::Publish(basic::Publish::default())),
            ),
        )
    }

    #[test]
    fn later_method_does_not_overtake_queued_publish() {
        let frames = Frames::default();
        let (channel, frame) = publish(1);
        let (_, resolver) = Promise::new("publish");
        frames.push_frames(channel, vec![frame], resolver);
        let (_, resolver) = Promise::<()>::new("method");
        frames.push(
            channel,
            AMQPFrame::Method(
                channel,
                AMQPClass::Basic(AMQPMethod::Ack(basic::Ack::default())),
            ),
            Box::new(resolver),
            None,
            None,
        );

        assert!(matches!(
            &*frames.pop().unwrap(),
            AMQPFrame::Method(_, AMQPClass::Basic(AMQPMethod::Publish(_)))
        ));
        assert!(matches!(
            &*frames.pop().unwrap(),
            AMQPFrame::Method(_, AMQPClass::Basic(AMQPMethod::Ack(_)))
        ));
    }

    #[test]
    fn paused_channel_does_not_block_other_publishes() {
        let frames = Frames::default();
        for channel in [1, 2] {
            let (_, resolver) = Promise::new("publish");
            frames.push_frames(channel, vec![publish(channel).1], resolver);
        }
        frames.set_flow(1, false);
        assert!(frames.has_ready());
        assert_eq!(frames.pop().unwrap().channel_id(), 2);
        assert!(!frames.has_ready());
        frames.set_flow(1, true);
        assert_eq!(frames.pop().unwrap().channel_id(), 1);
    }

    #[test]
    fn paused_publish_blocks_later_transaction_commit_on_same_channel() {
        let frames = Frames::default();
        frames.set_flow(1, false);
        let (_, resolver) = Promise::new("publish");
        frames.push_frames(1, vec![publish(1).1], resolver);
        let (_, resolver) = Promise::<()>::new("commit");
        frames.push(
            1,
            AMQPFrame::Method(
                1,
                AMQPClass::Tx(amq_protocol::protocol::tx::AMQPMethod::Commit(
                    amq_protocol::protocol::tx::Commit {},
                )),
            ),
            Box::new(resolver),
            None,
            None,
        );
        let (_, resolver) = Promise::<()>::new("other channel");
        frames.push(
            2,
            AMQPFrame::Method(2, AMQPClass::Basic(AMQPMethod::Ack(basic::Ack::default()))),
            Box::new(resolver),
            None,
            None,
        );

        assert_eq!(frames.pop().unwrap().channel_id(), 2);
        assert!(!frames.has_ready());
        frames.set_flow(1, true);
        assert!(matches!(
            &*frames.pop().unwrap(),
            AMQPFrame::Method(1, AMQPClass::Basic(AMQPMethod::Publish(_)))
        ));
        assert!(matches!(
            &*frames.pop().unwrap(),
            AMQPFrame::Method(
                1,
                AMQPClass::Tx(amq_protocol::protocol::tx::AMQPMethod::Commit(_))
            )
        ));
    }

    #[test]
    fn paused_publishes_are_deferred_at_enqueue() {
        let frames = Frames::default();
        frames.set_flow(1, false);
        for _ in 0..1000 {
            let (_, resolver) = Promise::new("publish");
            frames.push_frames(1, vec![publish(1).1], resolver);
        }
        assert!(!frames.has_ready());
        let inner = frames.lock_inner();
        assert!(inner.frames.is_empty());
        assert_eq!(inner.deferred_frames[&1].len(), 1000);
    }

    #[test]
    fn channel_flow_reply_passes_a_paused_publish() {
        for pause_before_enqueue in [false, true] {
            let frames = Frames::default();
            if pause_before_enqueue {
                frames.set_flow(1, false);
            }
            let (_, resolver) = Promise::new("publish");
            frames.push_frames(1, vec![publish(1).1], resolver);
            if !pause_before_enqueue {
                frames.set_flow(1, false);
            }
            let (_, resolver) = Promise::new("flow-ok");
            frames.push(
                1,
                AMQPFrame::Method(
                    1,
                    AMQPClass::Channel(amq_protocol::protocol::channel::AMQPMethod::FlowOk(
                        amq_protocol::protocol::channel::FlowOk { active: false },
                    )),
                ),
                Box::new(resolver.clone()),
                None,
                Some(resolver),
            );

            assert!(frames.has_ready());
            let reply = frames.pop().unwrap();
            assert!(matches!(
                &*reply,
                AMQPFrame::Method(
                    1,
                    AMQPClass::Channel(amq_protocol::protocol::channel::AMQPMethod::FlowOk(_))
                )
            ));
            frames.retry(reply);
            assert!(frames.pop().is_some());
            assert!(!frames.has_ready());

            frames.set_flow(1, true);
            assert!(matches!(
                &*frames.pop().unwrap(),
                AMQPFrame::Method(1, AMQPClass::Basic(AMQPMethod::Publish(_)))
            ));
        }
    }

    #[test]
    fn retried_publish_keeps_its_content_when_flow_pauses() {
        let frames = Frames::default();
        frames.retry(publish(1).1.into());
        frames.lock_inner().publish_frames.push_back(
            AMQPFrame::Header(
                1,
                amq_protocol::frame::AMQPContentHeader {
                    class_id: 60,
                    body_size: 0,
                    properties: crate::BasicProperties::default(),
                },
            )
            .into(),
        );
        frames.set_flow(1, false);
        assert!(frames.pop().is_none());
        assert!(!frames.has_ready());
        frames.set_flow(1, true);
        assert!(matches!(
            &*frames.pop().unwrap(),
            AMQPFrame::Method(1, AMQPClass::Basic(AMQPMethod::Publish(_)))
        ));
        assert!(matches!(&*frames.pop().unwrap(), AMQPFrame::Header(1, _)));
    }
}
