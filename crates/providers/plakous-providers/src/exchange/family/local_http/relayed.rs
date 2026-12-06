//! Portable family HTTP response from either host Fetch or a bound relay.

use crate::transport::{
    Bytes, Failure, Headers, StatusCode, host_http,
    relay::{RelayBodyFrame, RelayResponse},
};

pub enum Response {
    Direct(host_http::Response),
    Relayed {
        headers: Headers,
        response: Box<RelayResponse>,
    },
}

impl From<host_http::Response> for Response {
    fn from(response: host_http::Response) -> Self {
        Self::Direct(response)
    }
}

impl From<RelayResponse> for Response {
    fn from(response: RelayResponse) -> Self {
        Self::Relayed {
            headers: Headers::from_host(response.headers().clone()),
            response: Box::new(response),
        }
    }
}

impl Response {
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::Direct(response) => response.status(),
            Self::Relayed { response, .. } => response.status(),
        }
    }

    pub const fn headers(&self) -> &Headers {
        match self {
            Self::Direct(response) => response.headers(),
            Self::Relayed { headers, .. } => headers,
        }
    }

    pub fn into_body(self) -> ResponseBody {
        match self {
            Self::Direct(response) => ResponseBody::Direct(response.into_body()),
            Self::Relayed { response, .. } => ResponseBody::Relayed(response),
        }
    }
}

pub enum ResponseBody {
    Direct(host_http::ResponseBody),
    Relayed(Box<RelayResponse>),
}

impl ResponseBody {
    pub async fn next_chunk(&mut self) -> Option<Result<Bytes, Failure>> {
        match self {
            Self::Direct(body) => body.next_chunk().await,
            Self::Relayed(response) => loop {
                match response.next_frame().await? {
                    Ok(RelayBodyFrame::Data(bytes)) => break Some(Ok(bytes)),
                    Ok(RelayBodyFrame::Trailers(_)) => {}
                    Err(error) => break Some(Err(error)),
                }
            },
        }
    }

    pub async fn close(self) -> Result<(), Failure> {
        match self {
            Self::Direct(body) => body.close().await,
            Self::Relayed(response) => {
                response.close().await;
                Ok(())
            }
        }
    }

    pub async fn close_after_protocol_terminal(self) -> Result<(), Failure> {
        match self {
            Self::Direct(body) => body.close_after_protocol_terminal().await,
            Self::Relayed(response) => {
                response.close().await;
                Ok(())
            }
        }
    }
}
