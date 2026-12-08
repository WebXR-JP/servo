/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Mutex;

use glib::prelude::*;
use gstreamer_webrtc::{WebRTCDataChannel, WebRTCDataChannelState};
use servo_media_webrtc::thread::InternalEvent;
use servo_media_webrtc::{
    DataChannelEvent, DataChannelId, DataChannelInit, DataChannelMessage, DataChannelState,
    WebRtcController as WebRtcThread, WebRtcError,
};

pub struct GStreamerWebRtcDataChannel {
    channel: WebRTCDataChannel,
    id: DataChannelId,
    thread: WebRtcThread,
}

impl GStreamerWebRtcDataChannel {
    pub fn new(
        servo_channel_id: &DataChannelId,
        webrtc: &gstreamer::Element,
        thread: &WebRtcThread,
        init: &DataChannelInit,
    ) -> Result<Self, String> {
        let label = &init.label;
        let mut init_struct = gstreamer::Structure::builder("options")
            .field("ordered", init.ordered)
            .field("protocol", &init.protocol)
            .field("negotiated", init.negotiated)
            .build();

        if let Some(max_packet_life_time) = init.max_packet_life_time {
            init_struct.set_value(
                "max-packet-lifetime",
                i32::from(max_packet_life_time).to_send_value(),
            );
        }

        if let Some(max_retransmits) = init.max_retransmits {
            init_struct.set_value("max-retransmits", i32::from(max_retransmits).to_send_value());
        }

        if let Some(id) = init.id {
            init_struct.set_value("id", i32::from(id).to_send_value());
        }

        // webrtcbin は数値オプションを gst_structure_get_int で読むので i32 で渡す。
        // 不正な組み合わせ（negotiated で id 無しなど）では NULL を返すので、panic させずにエラーにする。
        let channel = webrtc
            .emit_by_name::<Option<WebRTCDataChannel>>("create-data-channel", &[&label, &init_struct])
            .ok_or_else(|| format!("webrtcbin が data channel を作れなかった (label={label:?})"))?;

        GStreamerWebRtcDataChannel::from(servo_channel_id, channel, thread)
    }

    pub fn from(
        id: &DataChannelId,
        channel: WebRTCDataChannel,
        thread: &WebRtcThread,
    ) -> Result<Self, String> {
        let id_ = *id;
        let thread_ = Mutex::new(thread.clone());
        channel.connect_on_open(move |_| {
            thread_
                .lock()
                .unwrap()
                .internal_event(InternalEvent::OnDataChannelEvent(
                    id_,
                    DataChannelEvent::Open,
                ));
        });

        let id_ = *id;
        let thread_ = Mutex::new(thread.clone());
        channel.connect_on_close(move |_| {
            thread_
                .lock()
                .unwrap()
                .internal_event(InternalEvent::OnDataChannelEvent(
                    id_,
                    DataChannelEvent::Close,
                ));
        });

        let id_ = *id;
        let thread_ = Mutex::new(thread.clone());
        channel.connect_on_error(move |_, error| {
            thread_
                .lock()
                .unwrap()
                .internal_event(InternalEvent::OnDataChannelEvent(
                    id_,
                    DataChannelEvent::Error(WebRtcError::Backend(error.to_string())),
                ));
        });

        let id_ = *id;
        let thread_ = Mutex::new(thread.clone());
        channel.connect_on_message_string(move |_, message| {
            let Some(message) = message.map(|s| s.to_owned()) else {
                return;
            };
            thread_
                .lock()
                .unwrap()
                .internal_event(InternalEvent::OnDataChannelEvent(
                    id_,
                    DataChannelEvent::OnMessage(DataChannelMessage::Text(message)),
                ));
        });

        let id_ = *id;
        let thread_ = Mutex::new(thread.clone());
        channel.connect_on_message_data(move |_, message| {
            let Some(message) = message.map(|b| b.to_owned()) else {
                return;
            };
            thread_
                .lock()
                .unwrap()
                .internal_event(InternalEvent::OnDataChannelEvent(
                    id_,
                    DataChannelEvent::OnMessage(DataChannelMessage::Binary(message.to_vec())),
                ));
        });

        let id_ = *id;
        let thread_ = Mutex::new(thread.clone());
        channel.connect_ready_state_notify(move |channel| {
            let ready_state = channel.ready_state();
            let ready_state = match ready_state {
                WebRTCDataChannelState::Connecting => DataChannelState::Connecting,
                WebRTCDataChannelState::Open => DataChannelState::Open,
                WebRTCDataChannelState::Closing => DataChannelState::Closing,
                WebRTCDataChannelState::Closed => DataChannelState::Closed,
                WebRTCDataChannelState::__Unknown(state) => DataChannelState::__Unknown(state),
                _ => return,
            };
            thread_
                .lock()
                .unwrap()
                .internal_event(InternalEvent::OnDataChannelEvent(
                    id_,
                    DataChannelEvent::StateChange(ready_state),
                ));
        });

        Ok(Self {
            id: *id,
            thread: thread.to_owned(),
            channel,
        })
    }

    pub fn send(&self, message: &DataChannelMessage) {
        match message {
            DataChannelMessage::Text(text) => self.channel.send_string(Some(text)),
            DataChannelMessage::Binary(data) => self
                .channel
                .send_data(Some(&glib::Bytes::from(data.as_slice()))),
        }
    }

    pub fn close(&self) {
        self.channel.close()
    }
}

impl Drop for GStreamerWebRtcDataChannel {
    fn drop(&mut self) {
        self.thread
            .internal_event(InternalEvent::OnDataChannelEvent(
                self.id,
                DataChannelEvent::Close,
            ));
    }
}
