#![allow(dead_code)]

use super::devices::{
    ClientDevice, ClientDeviceActive, UnifiDeviceBasic, /*UnifiDeviceFull,*/ UnifiSite,
};
use reqwest::{
    blocking::{Client, Response},
    header::{HeaderValue, REFERER},
    redirect, StatusCode
};
use serde::Deserialize;
use std::{borrow::Cow, collections::HashMap};
use std::time::Duration;
use thiserror::Error;
use zeroize::Zeroize;

#[derive(Debug, Clone, Deserialize)]
struct RespMeta {
    #[serde(rename(deserialize = "rc"))]
    result: RespResult,
    msg: Option<Box<str>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "lowercase")]
enum RespResult {
    Ok,
    Error,
}

#[derive(Debug, Clone, Deserialize)]
struct UnifiSitesResp {
    meta: RespMeta,
    data: Vec<UnifiSite>,
}

#[derive(Debug, Clone, Deserialize)]
struct UnifiDevicesBasicResp {
    meta: RespMeta,
    data: Vec<UnifiDeviceBasic>,
}

// #[derive(Debug, Clone, Deserialize)]
// struct UnifiDevicesFullResp {
//     meta: RespMeta,
//     data: Vec<UnifiDeviceFull>,
// }

#[derive(Debug, Clone, Deserialize)]
struct UnifiClientsAllResp {
    meta: RespMeta,
    data: Vec<ClientDevice>,
}

#[derive(Debug, Clone, Deserialize)]
struct UnifiClientsActiveResp {
    meta: RespMeta,
    data: Vec<ClientDeviceActive>,
}

#[derive(Error, Debug)]
pub(crate) enum UnifiAPIError {
    #[error("Error building reqwest client")]
    ClientError{ source: reqwest::Error },
    #[error("Invalid credentials")]
    LoginAuthenticationError { url: Box<str> },
    #[error("Error communicating with Unifi API, check your URL & try again")]
    ReqwestError{ source: reqwest::Error },
    #[error("Error parsing json from\n{url}")]
    JsonError {
        url: Box<str>,
        source: simd_json::Error,
    },
}

pub(crate) struct UnifiClient<'a> {
    client: Client,
    is_logged_in: bool,
    is_unifi_os: bool,
    server_url: &'a str,
    // unifi os responds with a CSRF token at login; send it on every request
    csrf_token: Option<HeaderValue>
}

impl<'a> UnifiClient<'a> {
    const UNIFI_OS_PREFIX: &'static str = "/proxy/network";
    const TIMEOUT_SECS: u64 = 15;

    pub(crate) fn new(
        server_url: &'a str,
        accept_invalid_certs: bool,
    ) -> Result<Self, UnifiAPIError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(Self::TIMEOUT_SECS))
            .danger_accept_invalid_certs(accept_invalid_certs)
            .cookie_store(true)
            .build()
            .map_err(|source| UnifiAPIError::ClientError{ source })?;
        let is_unifi_os = Self::detect_unifi_os(server_url, accept_invalid_certs)?;

        Ok(Self {
            client,
            is_logged_in: false,
            is_unifi_os,
            server_url,
            csrf_token: None
        })
    }

    /// unifi os responds to `GET /` with 200 (login page)
    /// legacy unifi network application responds with a redirect to `/manage`
    /// same check used by other unifi api libraries (e.g. aiounifi)
    fn detect_unifi_os(server_url: &str, accept_invalid_certs: bool) -> Result<bool, UnifiAPIError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(Self::TIMEOUT_SECS))
            .danger_accept_invalid_certs(accept_invalid_certs)
            .redirect(redirect::Policy::none())
            .build()
            .map_err(|source| UnifiAPIError::ClientError{ source })?;

        let is_unifi_os = match client.get(format!("{}/", server_url)).send() {
            Ok(resp) => resp.status() == StatusCode::OK,
            Err(_) => false
        };
        Ok(is_unifi_os)
    }

    fn build_url_api_path(&self, endpoint_path: &str) -> Box<str> {
        assert!(endpoint_path.starts_with('/'));
        if self.is_unifi_os{
            format!("{}{}/api{}", self.server_url, Self::UNIFI_OS_PREFIX, endpoint_path).into_boxed_str()
        } else {
            format!("{}/api{}", self.server_url, endpoint_path).into_boxed_str()
        }
    }

    pub(crate) fn is_logged_in(&self) -> bool {
        self.is_logged_in
    }

    pub(crate) fn login(
        &mut self,
        username: &mut str,
        password: &mut str,
    ) -> Result<(), UnifiAPIError> {
        let mut login_data: HashMap<&str, &mut str> = HashMap::new();
        login_data.insert("username", username);
        login_data.insert("password", password);

        let login_url_path = if self.is_unifi_os {
            "/auth/login"
        } else {
            "/login"
        };
        let url = format!("{}/api{}", self.server_url, login_url_path).into_boxed_str();
        let login_result = self
            .client
            .post(url.as_ref())
            .header(REFERER, "/login")
            .json(&login_data)
            .send();

        {
            // zeroize the user entered data for security
            login_data.iter_mut().for_each(|(_, v)| {
                v.zeroize();
            });
            std::mem::drop(login_data);
            password.zeroize();
            username.zeroize();
        };

        let login = {
            let mut login_resp = login_result
                .map_err(|source| UnifiAPIError::ReqwestError {
                    source,
                })?;

            // legacy controller returns http 400 for bad creds, unifi os returns 401
            if matches!(
                login_resp.status(),
                StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED
            ) {
                return Err(UnifiAPIError::LoginAuthenticationError { url });
            }

            if let Some(token) = login_resp.headers_mut().remove("x-csrf-token") {
                self.csrf_token = Some(token);
            }

            login_resp
                .error_for_status()
                .map_err(|source| UnifiAPIError::ReqwestError { source })?
        };

        if login.status().is_success() {
            self.is_logged_in = true;
            Ok(())
        } else {
            Err(UnifiAPIError::LoginAuthenticationError { url })
        }
    }

    fn api_call(
        &self,
        url: &str,
    ) -> Result<Response, UnifiAPIError> {
        let mut req = self.client.get(url);
        if let Some(token) = &self.csrf_token {
            req = req.header("X-CSRF-Token", token);
        }

        req.send()
            .and_then(Response::error_for_status)
            .map_err(|source| UnifiAPIError::ReqwestError { source })
    }

    pub(crate) fn get_sites(&self) -> Result<Vec<UnifiSite>, UnifiAPIError> {
        let url = self.build_url_api_path("/self/sites");
        let mut resp = self.api_call(&url)?;
        let sites: UnifiSitesResp = simd_json::serde::from_reader(&mut resp)
            .map_err(|source| UnifiAPIError::JsonError { url, source })?;
        Ok(sites.data)
    }

    pub(crate) fn get_site_devices_basic(
        &self,
        site_code: &str,
    ) -> Result<Vec<UnifiDeviceBasic>, UnifiAPIError> {
        let url = self.build_url_api_path(
            format!("/s/{}/stat/device-basic", site_code).as_str()
        );
        let mut resp = self.api_call(&url)?;
        let site_unifi_devices_basic: UnifiDevicesBasicResp = simd_json::serde::from_reader(&mut resp)
            .map_err(|source| UnifiAPIError::JsonError { url, source })?;
        Ok(site_unifi_devices_basic.data)
    }

    // pub(crate) fn get_site_devices_full(
    //     &mut self,
    //     site_code: &str,
    // ) -> Result<Vec<UnifiDeviceFull>, UnifiAPIError> {
    //     let url =
    //         format!("{}/api/s/{}/stat/device", self.server_url, site_code).into_boxed_str();
    //     let resp = self.api_call(&url)?;
    //     let site_unifi_devices_full: UnifiDevicesFullResp = simd_json::serde::from_reader(resp)
    //         .map_err(|source| UnifiAPIError::JsonError { url, source })?;
    //     Ok(site_unifi_devices_full.data)
    // }

    // pub(crate) fn get_site_device_mac(
    //     &mut self,
    //     site_code: &str,
    //     mac: &str,
    // ) -> Result<Vec<UnifiDeviceFull>, UnifiAPIError> {
    //     let url =
    //         format!("{}/api/s/{}/stat/device/{}", self.server_url, site_code, mac).into_boxed_str();
    //     let resp = self.api_call(&url)?;
    //     let site_unifi_device_mac: UnifiDevicesFullResp = simd_json::serde::from_reader(resp)
    //         .map_err(|source| UnifiAPIError::JsonError { url, source })?;
    //     Ok(site_unifi_device_mac.data)
    // }

    // pub(crate) fn get_site_clients_all(
    //     &mut self,
    //     site_code: &str,
    // ) -> Result<Vec<ClientDevice>, UnifiAPIError> {
    //     let url = format!("{}/api/s/{}/rest/user", self.server_url, site_code).into_boxed_str();
    //     let resp = self.api_call(&url)?;
    //     let site_client_devices_all: UnifiClientsAllResp = simd_json::serde::from_reader(resp)
    //         .map_err(|source| UnifiAPIError::JsonError { url, source })?;
    //     Ok(site_client_devices_all.data)
    // }

    // pub(crate) fn get_site_clients_active(
    //     &mut self,
    //     site_code: &str,
    // ) -> Result<Vec<ClientDeviceActive>, UnifiAPIError> {
    //     let url = format!("{}/api/s/{}/stat/sta", self.server_url, site_code).into_boxed_str();
    //     let resp = self.api_call(&url)?;
    //     let site_client_devices_active: UnifiClientsActiveResp =
    //         simd_json::serde::from_reader(resp)
    //             .map_err(|source| UnifiAPIError::JsonError { url, source })?;
    //     Ok(site_client_devices_active.data)
    // }
}
