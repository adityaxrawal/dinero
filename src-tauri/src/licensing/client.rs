//! HTTP client for the licensing service.
//!
//! Sends only what entitlement requires -- licence key, device fingerprint,
//! subscription status. No transaction, balance or payee data is ever
//! included, which is the commitment the privacy disclosure makes about this
//! channel.
use anyhow::Result;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::network_client::NetworkClient;

#[derive(Serialize)]
pub struct ActivateRequest {
    pub email: String,
    pub razorpay_payment_id: String,
    pub razorpay_signature: String,
    pub device_id: String,
    pub billing_interval: String,
}

#[derive(Debug, Deserialize)]
pub struct LicenseResponse {
    pub jwt: String,
    pub status: String,
    /// Entitlement (TRIAL/ACTIVE/PAST_DUE/LOCKED). `status` is only the
    /// operation result ("validated"/"activated") and is not an entitlement.
    #[serde(default)]
    pub state: Option<String>,
    /// Set by start-trial: when the server-registered trial ends.
    #[serde(default)]
    pub trial_ends_at: Option<String>,
}

#[derive(Serialize)]
pub struct RestoreRequest {
    pub email: String,
    pub razorpay_payment_id: String,
    pub device_id: String,
}

#[derive(Serialize)]
pub struct StartTrialRequest {
    pub device_id: String,
}

#[derive(Deserialize)]
struct LicensingErrorResponse {
    code: String,
    #[allow(dead_code)]
    message: Option<String>,
}

#[derive(Serialize)]
pub struct ValidateRequest {
    pub device_id: String,
    /// The current (possibly expired) license token, proving this device holds
    /// the licence; the server refuses validate/deactivate without it (M16).
    pub jwt: String,
}

#[derive(Serialize)]
pub struct CreateOrderRequest {
    pub email: String,
    pub plan_id: String,
}

#[derive(Debug, Deserialize)]
pub struct CreateOrderResponse {
    pub order_id: String,
    pub amount: i64,
    pub currency: String,
    pub key_id: String,
}

pub struct LicensingClient {
    network: NetworkClient,
    base_url: String,
}

impl LicensingClient {
    /// Builds a client for the licensing service.
    pub fn new(base_url: String, db_pool: deadpool_sqlite::Pool) -> Self {
        Self {
            network: NetworkClient::new(db_pool),
            base_url,
        }
    }

    /// POSTs `req` as JSON to `path` on the licensing service.
    async fn post(&self, path: &str, req: &impl Serialize) -> Result<reqwest::Response> {
        let url = format!("{}{}", self.base_url, path);
        let builder = self.network.client().post(&url).json(req);
        Ok(self.network.execute("licensing_backend", builder).await?)
    }

    /// POSTs `req` and decodes the success body. On failure the error is the
    /// server's error `code` when it sent one (the UI maps codes to messages),
    /// else `failure`.
    async fn post_for<T: DeserializeOwned>(
        &self,
        path: &str,
        req: &impl Serialize,
        failure: &str,
    ) -> Result<T> {
        let res = self.post(path, req).await?;
        if !res.status().is_success() {
            if let Ok(body) = res.json::<LicensingErrorResponse>().await {
                anyhow::bail!(body.code);
            }
            anyhow::bail!("{failure}");
        }
        Ok(res.json::<T>().await?)
    }

    /// Activates a licence for this device.
    pub async fn activate(&self, req: ActivateRequest) -> Result<LicenseResponse> {
        self.post_for(
            "/api/license/activate",
            &req,
            "Licensing Backend activation request failed",
        )
        .await
    }

    /// Validates the licence, returning current entitlement.
    pub async fn validate(&self, req: ValidateRequest) -> Result<LicenseResponse> {
        let res = self.post("/api/license/validate", &req).await?;
        res.error_for_status_ref()?;
        Ok(res.json::<LicenseResponse>().await?)
    }

    /// Restores a paid licence to this device (email + payment id).
    pub async fn restore(&self, req: RestoreRequest) -> Result<LicenseResponse> {
        self.post_for(
            "/api/license/restore",
            &req,
            "Licensing Backend restore request failed",
        )
        .await
    }

    /// Registers (or resumes) this device's trial with the server.
    pub async fn start_trial(&self, req: StartTrialRequest) -> Result<LicenseResponse> {
        self.post_for(
            "/api/license/start-trial",
            &req,
            "Licensing Backend start-trial request failed",
        )
        .await
    }

    /// Deactivates this device's binding.
    pub async fn deactivate(&self, req: ValidateRequest) -> Result<()> {
        let res = self.post("/api/license/deactivate", &req).await?;
        res.error_for_status_ref()?;
        Ok(())
    }

    /// Creates a payment order for a purchase.
    pub async fn create_order(&self, req: CreateOrderRequest) -> Result<CreateOrderResponse> {
        self.post_for(
            "/api/billing/create-order",
            &req,
            "Order creation request failed",
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_licensing_backend_receives_no_financial_data_on_validate() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/api/license/validate")
            .match_body(mockito::Matcher::Json(serde_json::json!({
                "device_id": "some-device-id",
                "jwt": "token"
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jwt":"mock_jwt","status":"active"}"#)
            .create_async()
            .await;

        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

        let client = LicensingClient::new(server.url(), pool);
        let res = client
            .validate(ValidateRequest {
                device_id: "some-device-id".to_string(),
                jwt: "token".to_string(),
            })
            .await
            .unwrap();

        assert_eq!(res.status, "active");
        mock.assert_async().await;
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    /// M16 follow-up: restore sends email + payment id + device and surfaces
    /// the server's error code.
    #[tokio::test]
    async fn restore_sends_receipt_details_and_surfaces_error_codes() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/api/license/restore")
            .match_body(mockito::Matcher::Json(serde_json::json!({
                "email": "u@e.com",
                "razorpay_payment_id": "pay_1",
                "device_id": "dev"
            })))
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(r#"{"code":"LICENSE_INVALID","message":"x"}"#)
            .create_async()
            .await;
        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();
        let err = LicensingClient::new(server.url(), pool)
            .restore(RestoreRequest {
                email: "u@e.com".into(),
                razorpay_payment_id: "pay_1".into(),
                device_id: "dev".into(),
            })
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "LICENSE_INVALID");
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn activate_surfaces_device_already_bound_distinctly() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/api/license/activate")
            .with_status(409)
            .with_header("content-type", "application/json")
            .with_body(r#"{"code":"DEVICE_ALREADY_BOUND","message":"License already bound to another device"}"#)
            .create_async()
            .await;

        let temp_dir = std::env::temp_dir().join(format!("dinero_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pool = crate::db::init_db(temp_dir.join("test.db")).await.unwrap();

        let client = LicensingClient::new(server.url(), pool);
        let err = client
            .activate(ActivateRequest {
                email: "test@example.com".to_string(),
                razorpay_payment_id: "pay_1".to_string(),
                razorpay_signature: "sig".to_string(),
                device_id: "some-device".to_string(),
                billing_interval: "monthly".to_string(),
            })
            .await
            .unwrap_err();

        assert_eq!(err.to_string(), "DEVICE_ALREADY_BOUND");
        mock.assert_async().await;
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
