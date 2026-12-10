#![allow(dead_code)]

use super::devices::{
    ClientDevice, ClientDeviceActive, UnifiDeviceBasic, /*UnifiDeviceFull,*/ UnifiSite,
};
use reqwest::{
    blocking::Client,
    header::{HeaderValue, REFERER},
    redirect, StatusCode,
};
use serde::Deserialize;
use std::collections::HashMap;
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
    server_url: &'a str,
    is_logged_in: bool,
    // "" for a classic Network Application (e.g. :8443)
    // "/proxy/network" for UniFi OS (UDM/UCG/Cloud Key Gen2+/UniFi OS Server)
    api_prefix: &'static str,
    // UniFi OS hands back a CSRF token at login; send it on every request
    csrf_token: Option<HeaderValue>,
}

const UNIFI_OS_PREFIX: &str = "/proxy/network";

impl<'a> UnifiClient<'a> {
    pub(crate) fn new(
        server_url: &'a str,
        accept_invalid_certs: bool,
    ) -> Result<Self, UnifiAPIError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(15))
            .danger_accept_invalid_certs(accept_invalid_certs)
            .cookie_store(true)
            .build()
            .map_err(|source| UnifiAPIError::ClientError{ source })?;

        let api_prefix = if Self::detect_unifi_os(server_url, accept_invalid_certs) {
            UNIFI_OS_PREFIX
        } else {
            ""
        };

        Ok(Self {
            client,
            server_url,
            is_logged_in: false,
            api_prefix,
            csrf_token: None,
        })
    }

    /// UniFi OS answers `GET /` with 200 (it serves its own login page),
    /// while a classic Network Application answers with a redirect to `/manage`.
    /// Same check other UniFi API libraries (e.g. aiounifi) use.
    fn detect_unifi_os(server_url: &str, accept_invalid_certs: bool) -> bool {
        let Ok(probe) = Client::builder()
            .timeout(Duration::from_secs(10))
            .danger_accept_invalid_certs(accept_invalid_certs)
            .redirect(redirect::Policy::none())
            .build()
        else {
            return false;
        };
        match probe.get(format!("{}/", server_url)).send() {
            Ok(resp) => resp.status() == StatusCode::OK,
            Err(_) => false,
        }
    }

    pub(crate) fn is_unifi_os(&self) -> bool {
        !self.api_prefix.is_empty()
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

        let mut login_result = self.send_login(&login_data);

        // if detection guessed wrong (e.g. something in front of the controller
        // changed the response to `GET /`), the login endpoint 404s; try the other style
        if matches!(&login_result, Ok(r) if r.status() == StatusCode::NOT_FOUND) {
            self.api_prefix = if self.is_unifi_os() { "" } else { UNIFI_OS_PREFIX };
            login_result = self.send_login(&login_data);
        }
        let url = self.login_url();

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
            let login_response = login_result
                .map_err(|source| UnifiAPIError::ReqwestError {
                    source,
                })?;
            // classic controller returns HTTP 400 for bad creds, UniFi OS returns 401
            if matches!(
                login_response.status(),
                StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED
            ) {
                return Err(UnifiAPIError::LoginAuthenticationError { url });
            }
            if let Some(token) = login_response.headers().get("x-csrf-token") {
                self.csrf_token = Some(token.clone());
            }
            login_response
                .error_for_status()
                .map_err(|source| UnifiAPIError::ReqwestError {
                    source,
                })?
        };
        if login.status().is_success() {
            self.is_logged_in = true;
            Ok(())
        } else {
            Err(UnifiAPIError::LoginAuthenticationError { url })
        }
    }

    fn login_url(&self) -> Box<str> {
        if self.is_unifi_os() {
            format!("{}/api/auth/login", self.server_url).into_boxed_str()
        } else {
            format!("{}/api/login", self.server_url).into_boxed_str()
        }
    }

    fn send_login(
        &self,
        login_data: &HashMap<&str, &mut str>,
    ) -> reqwest::Result<reqwest::blocking::Response> {
        self.client
            .post(self.login_url().as_ref())
            .header(REFERER, "/login")
            .json(login_data)
            .send()
    }

    /// base URL for Network Application API calls
    fn api_base(&self) -> String {
        format!("{}{}", self.server_url, self.api_prefix)
    }

    fn api_call(
        &mut self,
        url: &str,
    ) -> Result<reqwest::blocking::Response, UnifiAPIError> {
        let mut req = self.client.get(url);
        if let Some(token) = &self.csrf_token {
            req = req.header("X-CSRF-Token", token.clone());
        }
        let resp = req
            .send()
            .map_err(|source| UnifiAPIError::ReqwestError {
                source
            })?
            .error_for_status()
            .map_err(|source| UnifiAPIError::ReqwestError {
                source
            })?;
        Ok(resp)
    }

    pub(crate) fn get_sites(&mut self) -> Result<Vec<UnifiSite>, UnifiAPIError> {
        let url = format!("{}/api/self/sites", self.api_base()).into_boxed_str();
        let resp = self.api_call(&url)?;
        let sites: UnifiSitesResp = simd_json::serde::from_reader(resp)
            .map_err(|source| UnifiAPIError::JsonError { url, source })?;
        Ok(sites.data)
    }

    pub(crate) fn get_site_devices_basic(
        &mut self,
        site_code: &str,
    ) -> Result<Vec<UnifiDeviceBasic>, UnifiAPIError> {
        let url =
            format!("{}/api/s/{}/stat/device-basic", self.api_base(), site_code).into_boxed_str();
        let resp = self.api_call(&url)?;
        let site_unifi_devices_basic: UnifiDevicesBasicResp =
            simd_json::serde::from_reader(resp)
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
