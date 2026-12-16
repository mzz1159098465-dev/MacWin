use anyhow::{Result, ensure};
use snow::{Builder, StatelessTransportState};
use std::sync::Arc;
use std::{
    io::{Read, Write},
    net::TcpStream,
    time::Duration,
};

pub struct Lane {
    socket: TcpStream,
    cipher: Arc<StatelessTransportState>,
    nonce: u64,
    read_nonce: u64,
    buf: Vec<u8>,
}
impl Lane {
    pub fn timeout(&self, d: Duration) -> Result<()> {
        self.socket.set_read_timeout(Some(d))?;
        self.socket.set_write_timeout(Some(d))?;
        Ok(())
    }
    pub fn open(
        mut socket: TcpStream,
        key: &[u8; 32],
        client: bool,
        context: &[u8],
    ) -> Result<Self> {
        socket.set_nodelay(true)?;
        socket.set_read_timeout(Some(Duration::from_secs(6)))?;
        socket.set_write_timeout(Some(Duration::from_secs(15)))?;
        let builder = Builder::new("Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s".parse()?)
            .psk(0, key)
            .prologue(context);
        let mut hs = if client {
            builder.build_initiator()?
        } else {
            builder.build_responder()?
        };
        let mut buf = [0; 256];
        for send in [client, !client] {
            if send {
                let n = hs.write_message(&[], &mut buf)?;
                socket.write_all(&(n as u16).to_be_bytes())?;
                socket.write_all(&buf[..n])?;
            } else {
                let mut len = [0; 2];
                socket.read_exact(&mut len)?;
                let n = u16::from_be_bytes(len) as usize;
                ensure!(n <= buf.len());
                socket.read_exact(&mut buf[..n])?;
                hs.read_message(&buf[..n], &mut [0; 256])?;
            }
        }
        socket.set_read_timeout(None)?;
        Ok(Self {
            socket,
            cipher: Arc::new(hs.into_stateless_transport_mode()?),
            nonce: 0,
            read_nonce: 0,
            buf: vec![0; 65538],
        })
    }
    pub fn reader(&self) -> Result<Self> {
        Ok(Self {
            socket: self.socket.try_clone()?,
            cipher: self.cipher.clone(),
            nonce: 0,
            read_nonce: self.read_nonce,
            buf: vec![0; 65538],
        })
    }
    pub fn send(&mut self, data: &[u8]) -> Result<()> {
        for chunk in data.chunks(61440) {
            let n = self
                .cipher
                .write_message(self.nonce, chunk, &mut self.buf[2..])?;
            self.nonce += 1;
            self.buf[..2].copy_from_slice(&(n as u16).to_be_bytes());
            self.socket.write_all(&self.buf[..2 + n])?;
        }
        Ok(())
    }
    pub fn read(&mut self, out: &mut [u8]) -> Result<()> {
        for chunk in out.chunks_mut(61440) {
            let mut len = [0; 2];
            self.socket.read_exact(&mut len)?;
            let n = u16::from_be_bytes(len) as usize;
            ensure!(n == chunk.len() + 16);
            self.socket.read_exact(&mut self.buf[..n])?;
            self.cipher
                .read_message(self.read_nonce, &self.buf[..n], chunk)?;
            self.read_nonce += 1;
        }
        Ok(())
    }
    pub fn number(&mut self) -> Result<u64> {
        let mut b = [0; 8];
        self.read(&mut b)?;
        Ok(u64::from_be_bytes(b))
    }
    pub fn put(&mut self, n: u64) -> Result<()> {
        self.send(&n.to_be_bytes())
    }
    pub fn blob(&mut self, max: usize) -> Result<Vec<u8>> {
        let n = self.number()? as usize;
        ensure!(n <= max);
        let mut b = vec![0; n];
        self.read(&mut b)?;
        Ok(b)
    }
    pub fn write_blob(&mut self, b: &[u8]) -> Result<()> {
        self.put(b.len() as u64)?;
        self.send(b)
    }
}
