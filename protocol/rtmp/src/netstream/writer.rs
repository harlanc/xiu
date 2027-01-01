use {
    super::errors::NetStreamError,
    crate::{
        chunk::{define as chunk_define, packetizer::ChunkPacketizer, ChunkInfo},
        messages::define as messages_define,
    },
    indexmap::IndexMap,
    tokio::io::AsyncWrite,
    xflv::amf0::{amf0_writer::Amf0Writer, define::Amf0ValueType},
};

pub struct NetStreamWriter<'a, W> {
    amf0_writer: Amf0Writer,
    packetizer: ChunkPacketizer<'a, W>,
}

impl<'a, W: AsyncWrite + Unpin> NetStreamWriter<'a, W> {
    pub fn new(io: &'a mut W) -> Self {
        Self {
            amf0_writer: Amf0Writer::new(),
            packetizer: ChunkPacketizer::new(io),
        }
    }
    async fn write_chunk(&mut self, msg_stream_id: u32) -> Result<(), NetStreamError> {
        let data = self.amf0_writer.extract_current_bytes();

        let mut chunk_info = ChunkInfo::new(
            chunk_define::csid_type::COMMAND_AMF0_AMF3,
            chunk_define::chunk_type::TYPE_0,
            0,
            data.len() as u32,
            messages_define::msg_type_id::COMMAND_AMF0,
            msg_stream_id,
            data,
        );

        self.packetizer.write_chunk(&mut chunk_info).await?;
        Ok(())
    }
    pub async fn write_play(
        &mut self,
        transaction_id: &f64,
        stream_name: &str,
        start: &f64,
        duration: &f64,
        reset: &bool,
    ) -> Result<(), NetStreamError> {
        self.amf0_writer.write_string(&String::from("play"))?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;
        self.amf0_writer.write_string(stream_name)?;
        self.amf0_writer.write_number(start)?;
        self.amf0_writer.write_number(duration)?;
        self.amf0_writer.write_bool(reset)?;

        self.write_chunk(0).await
    }
    pub async fn write_delete_stream(
        &mut self,
        transaction_id: &f64,
        stream_id: &f64,
    ) -> Result<(), NetStreamError> {
        self.amf0_writer
            .write_string(&String::from("deleteStream"))?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;
        self.amf0_writer.write_number(stream_id)?;

        self.write_chunk(0).await
    }

    pub async fn write_close_stream(
        &mut self,
        transaction_id: &f64,
        stream_id: &f64,
    ) -> Result<(), NetStreamError> {
        self.amf0_writer
            .write_string(&String::from("closeStream"))?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;
        self.amf0_writer.write_number(stream_id)?;

        self.write_chunk(0).await
    }

    pub async fn write_release_stream(
        &mut self,
        transaction_id: &f64,
        stream_name: &str,
    ) -> Result<(), NetStreamError> {
        self.amf0_writer
            .write_string(&String::from("releaseStream"))?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;
        self.amf0_writer.write_string(stream_name)?;

        self.write_chunk(0).await
    }

    pub async fn write_fcpublish(
        &mut self,
        transaction_id: &f64,
        stream_name: &str,
    ) -> Result<(), NetStreamError> {
        self.amf0_writer.write_string(&String::from("FCPublish"))?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;
        self.amf0_writer.write_string(stream_name)?;

        self.write_chunk(0).await
    }

    #[allow(dead_code)]
    async fn write_receive_audio(
        &mut self,
        transaction_id: &f64,
        enable: &bool,
    ) -> Result<(), NetStreamError> {
        self.amf0_writer
            .write_string(&String::from("receiveAudio"))?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;
        self.amf0_writer.write_bool(enable)?;

        self.write_chunk(0).await
    }
    #[allow(dead_code)]
    async fn write_receive_video(
        &mut self,
        transaction_id: &f64,
        enable: &bool,
    ) -> Result<(), NetStreamError> {
        self.amf0_writer
            .write_string(&String::from("receiveVideo"))?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;
        self.amf0_writer.write_bool(enable)?;

        self.write_chunk(0).await
    }
    pub async fn write_publish(
        &mut self,
        transaction_id: &f64,
        stream_name: &str,
        stream_type: &str,
    ) -> Result<(), NetStreamError> {
        self.amf0_writer.write_string(&String::from("publish"))?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;
        self.amf0_writer.write_string(stream_name)?;
        self.amf0_writer.write_string(stream_type)?;

        self.write_chunk(0).await
    }
    #[allow(dead_code)]
    async fn write_seek(&mut self, transaction_id: &f64, ms: &f64) -> Result<(), NetStreamError> {
        self.amf0_writer.write_string(&String::from("seek"))?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;
        self.amf0_writer.write_number(ms)?;

        self.write_chunk(0).await
    }
    #[allow(dead_code)]
    async fn write_pause(
        &mut self,
        transaction_id: &f64,
        pause: &bool,
        ms: &f64,
    ) -> Result<(), NetStreamError> {
        self.amf0_writer.write_string(&String::from("pause"))?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;
        self.amf0_writer.write_bool(pause)?;
        self.amf0_writer.write_number(ms)?;

        self.write_chunk(0).await
    }

    #[allow(dead_code)]
    async fn write_on_bw_done(
        &mut self,
        transaction_id: &f64,
        bandwidth: &f64,
    ) -> Result<(), NetStreamError> {
        self.amf0_writer.write_string(&String::from("onBWDone"))?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;
        self.amf0_writer.write_number(bandwidth)?;

        self.write_chunk(0).await
    }

    pub async fn write_on_status(
        &mut self,
        transaction_id: &f64,
        level: &str,
        code: &str,
        description: &str,
    ) -> Result<(), NetStreamError> {
        self.amf0_writer.write_string(&String::from("onStatus"))?;
        self.amf0_writer.write_number(transaction_id)?;
        self.amf0_writer.write_null()?;

        let mut properties_map = IndexMap::new();

        properties_map.insert(
            String::from("level"),
            Amf0ValueType::UTF8String(level.to_owned()),
        );
        properties_map.insert(
            String::from("code"),
            Amf0ValueType::UTF8String(code.to_owned()),
        );
        properties_map.insert(
            String::from("description"),
            Amf0ValueType::UTF8String(description.to_owned()),
        );

        self.amf0_writer.write_object(&properties_map)?;

        self.write_chunk(1).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::unpacketizer::{ChunkUnpacketizer, UnpackResult};
    use crate::messages::{define::RtmpMessageData, parser::MessageParser};
    use xflv::amf0::define::Amf0ValueType::*;

    #[tokio::test]
    async fn stream_control_commands_keep_transaction_and_argument_order() {
        let mut wire = Vec::new();
        let mut writer = NetStreamWriter::new(&mut wire);
        writer.write_delete_stream(&1., &42.).await.unwrap();
        writer.write_close_stream(&2., &42.).await.unwrap();
        writer.write_release_stream(&3., "live").await.unwrap();
        writer.write_fcpublish(&4., "live").await.unwrap();
        writer.write_receive_audio(&5., &true).await.unwrap();
        writer.write_receive_video(&6., &false).await.unwrap();
        writer.write_seek(&7., &30.).await.unwrap();
        writer.write_pause(&8., &false, &31.).await.unwrap();
        writer.write_on_bw_done(&9., &512.).await.unwrap();
        let mut parser = ChunkUnpacketizer::new();
        parser.extend_data(&wire);
        let UnpackResult::Chunks(chunks) = parser.read_chunks().unwrap() else {
            panic!("missing commands")
        };
        let expected = [
            ("deleteStream", vec![Number(42.)]),
            ("closeStream", vec![Number(42.)]),
            ("releaseStream", vec![UTF8String("live".into())]),
            ("FCPublish", vec![UTF8String("live".into())]),
            ("receiveAudio", vec![Boolean(true)]),
            ("receiveVideo", vec![Boolean(false)]),
            ("seek", vec![Number(30.)]),
            ("pause", vec![Boolean(false), Number(31.)]),
            ("onBWDone", vec![Number(512.)]),
        ];
        assert_eq!(chunks.len(), expected.len());
        for (i, (chunk, (name, args))) in chunks.into_iter().zip(expected).enumerate() {
            let Some(RtmpMessageData::Amf0Command {
                command_name,
                transaction_id,
                command_object,
                others,
            }) = MessageParser::new(chunk).parse().unwrap()
            else {
                panic!("expected {name}")
            };
            assert_eq!(command_name, UTF8String(name.into()));
            assert_eq!(transaction_id, Number((i + 1) as f64));
            assert_eq!(command_object, Null);
            assert_eq!(others, args);
        }
    }
}
