// btleplug Source Code File
//
// Copyright 2020 Nonpolynomial Labs LLC. All rights reserved.
//
// Licensed under the BSD 3-Clause license. See LICENSE file in the project root
// for full license information.
//
// Some portions of this file are taken and/or modified from Rumble
// (https://github.com/mwylde/rumble), using a dual MIT/Apache License under the
// following copyright:
//
// Copyright (c) 2014 The Rust Project Developers

use std::time::Duration;

use crate::{Error, Result, api::BDAddr, winrtble::utils};
use log::{debug, trace, warn};
use tokio::time::timeout;
use windows::{
    Devices::Bluetooth::{
        BluetoothCacheMode, BluetoothConnectionStatus, BluetoothLEDevice,
        BluetoothLEPreferredConnectionParameters, BluetoothLEPreferredConnectionParametersRequest,
        GenericAttributeProfile::{
            GattCharacteristic, GattCommunicationStatus, GattDescriptor, GattDeviceService,
            GattDeviceServicesResult, GattOpenStatus, GattSession, GattSharingMode,
        },
    },
    Foundation::TypedEventHandler,
};
use windows_future::IAsyncOperation;

const GATT_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

// The caller may cancel discovery before the per-query timeout expires.
struct PendingQuery<'a, T: windows::core::RuntimeType + 'static>(Option<&'a IAsyncOperation<T>>);

impl<T: windows::core::RuntimeType + 'static> Drop for PendingQuery<'_, T> {
    fn drop(&mut self) {
        if let Some(operation) = self.0
            && let Err(error) = operation.Cancel()
        {
            debug!("Failed to cancel GATT discovery: {error:?}");
        }
    }
}

async fn discover_gatt_metadata<T: windows::core::RuntimeType + 'static>(
    attribute: &str,
    query: impl Fn(BluetoothCacheMode) -> windows::core::Result<IAsyncOperation<T>>,
) -> Result<T> {
    // Windows queries the device on a cache miss and invalidates the cache on
    // Service Changed. Starting uncached can stall subsequent requests (#325).
    for cache_mode in [BluetoothCacheMode::Cached, BluetoothCacheMode::Uncached] {
        let operation = query(cache_mode)?;
        let mut pending = PendingQuery(Some(&operation));
        match timeout(GATT_DISCOVERY_TIMEOUT, operation.clone().into_future()).await {
            Ok(result) => {
                pending.0 = None;
                return Ok(result?);
            }
            Err(_) => {
                drop(pending);
                if cache_mode == BluetoothCacheMode::Cached {
                    warn!("Cached GATT {attribute} discovery timed out; retrying uncached");
                }
            }
        }
    }
    warn!("Uncached GATT {attribute} discovery timed out");
    Err(Error::TimedOut(GATT_DISCOVERY_TIMEOUT * 2))
}

pub type ConnectedEventHandler = Box<dyn Fn(bool) + Send>;
pub type MaxPduSizeChangedEventHandler = Box<dyn Fn(u16) + Send>;

pub struct BLEDevice {
    pub(crate) device: BluetoothLEDevice,
    gatt_session: GattSession,
    connection_token: i64,
    pdu_change_token: i64,
    services: Vec<GattDeviceService>,
    preferred_parameters_request: Option<BluetoothLEPreferredConnectionParametersRequest>,
}

impl BLEDevice {
    pub async fn new(
        address: BDAddr,
        connection_status_changed: ConnectedEventHandler,
        max_pdu_size_changed: MaxPduSizeChangedEventHandler,
    ) -> Result<Self> {
        let async_op = BluetoothLEDevice::FromBluetoothAddressAsync(address.into())
            .map_err(|_| Error::DeviceNotFound)?;
        let device = async_op.await.map_err(|_| Error::DeviceNotFound)?;

        let async_op = GattSession::FromDeviceIdAsync(&device.BluetoothDeviceId()?)
            .map_err(|_| Error::DeviceNotFound)?;
        let gatt_session = async_op.await.map_err(|_| Error::DeviceNotFound)?;

        let connection_status_handler =
            TypedEventHandler::<BluetoothLEDevice, _>::new(move |sender, _| {
                if let Some(sender) = sender.as_ref() {
                    let is_connected = sender.ConnectionStatus().ok()
                        == Some(BluetoothConnectionStatus::Connected);
                    connection_status_changed(is_connected);
                    trace!("state {:?}", sender.ConnectionStatus());
                }
                Ok(())
            });
        let connection_token = device
            .ConnectionStatusChanged(&connection_status_handler)
            .map_err(|_| Error::Other("Could not add connection status handler".into()))?;

        max_pdu_size_changed(gatt_session.MaxPduSize()?);
        let max_pdu_size_changed_handler =
            TypedEventHandler::<GattSession, _>::new(move |sender, _| {
                if let Some(sender) = sender.as_ref()
                    && let Ok(size) = sender.MaxPduSize()
                {
                    max_pdu_size_changed(size);
                }
                Ok(())
            });
        let pdu_change_token = gatt_session
            .MaxPduSizeChanged(&max_pdu_size_changed_handler)
            .map_err(|_| Error::Other("Could not add max pdu size changed handler".into()))?;

        Ok(BLEDevice {
            device,
            gatt_session,
            connection_token,
            pdu_change_token,
            services: vec![],
            preferred_parameters_request: None,
        })
    }

    async fn get_gatt_services(
        &self,
        cache_mode: BluetoothCacheMode,
    ) -> Result<GattDeviceServicesResult> {
        let winrt_error = |e| Error::Other(format!("{:?}", e).into());
        let async_op = self
            .device
            .GetGattServicesWithCacheModeAsync(cache_mode)
            .map_err(winrt_error)?;
        let mut pending = PendingQuery(Some(&async_op));
        let service_result = async_op.clone().await;
        pending.0 = None;
        let service_result = service_result.map_err(winrt_error)?;
        Ok(service_result)
    }

    pub fn name(&self) -> windows::core::Result<windows::core::HSTRING> {
        self.device.Name()
    }

    pub async fn connect(&self) -> Result<()> {
        if self.is_connected().await? {
            return Ok(());
        }

        let service_result = self.get_gatt_services(BluetoothCacheMode::Uncached).await?;
        let status = service_result.Status().map_err(|_| Error::DeviceNotFound)?;
        utils::to_error(status)
    }

    pub(crate) async fn is_connected(&self) -> Result<bool> {
        let winrt_error = |e| Error::Other(format!("{:?}", e).into());
        let status = self.device.ConnectionStatus().map_err(winrt_error)?;

        Ok(status == BluetoothConnectionStatus::Connected)
    }

    // Only open services that refused discovery. Opening every optional service
    // would add a separate timeout to the normal connection path.
    async fn open_for_discovery(service: &GattDeviceService) -> bool {
        let operation = match service.OpenAsync(GattSharingMode::SharedReadAndWrite) {
            Ok(operation) => operation,
            Err(error) => {
                debug!("GATT service open failed: {error:?}");
                return false;
            }
        };
        let mut pending = PendingQuery(Some(&operation));
        match timeout(GATT_DISCOVERY_TIMEOUT, operation.clone().into_future()).await {
            Ok(result) => {
                pending.0 = None;
                debug!("GATT service open result: {result:?}");
                matches!(
                    result,
                    Ok(GattOpenStatus::Success | GattOpenStatus::AlreadyOpened)
                )
            }
            Err(_) => {
                warn!("GATT service open timed out after access denial");
                false
            }
        }
    }

    pub async fn get_characteristics(
        service: &GattDeviceService,
    ) -> Result<Vec<GattCharacteristic>> {
        let query = |cache_mode| service.GetCharacteristicsWithCacheModeAsync(cache_mode);
        let mut async_result = discover_gatt_metadata("characteristic", query).await?;
        if async_result.Status()? == GattCommunicationStatus::AccessDenied
            && Self::open_for_discovery(service).await
        {
            async_result = discover_gatt_metadata("characteristic", query).await?;
        }

        match async_result.Status() {
            Ok(GattCommunicationStatus::Success) => {
                let results = async_result.Characteristics()?;
                debug!("characteristics {:?}", results.Size());
                Ok(results.into_iter().collect())
            }
            Ok(GattCommunicationStatus::ProtocolError) => Err(Error::Other(
                format!(
                    "get_characteristics for {:?} encountered a protocol error",
                    service
                )
                .into(),
            )),
            Ok(status) => Err(Error::Other(
                format!("GATT characteristic discovery failed: {status:?}").into(),
            )),
            Err(e) => Err(Error::Other(
                format!("get_characteristics for {:?} failed: {:?}", service, e).into(),
            )),
        }
    }

    pub async fn get_characteristic_descriptors(
        characteristic: &GattCharacteristic,
    ) -> Result<Vec<GattDescriptor>> {
        let async_result = discover_gatt_metadata("descriptor", |cache_mode| {
            characteristic.GetDescriptorsWithCacheModeAsync(cache_mode)
        })
        .await?;
        let status = async_result.Status();
        if status == Ok(GattCommunicationStatus::Success) {
            let results = async_result.Descriptors()?;
            debug!("descriptors {:?}", results.Size());
            Ok(results.into_iter().collect())
        } else {
            Err(Error::Other(
                format!(
                    "get_characteristic_descriptors for {:?} failed: {:?}",
                    characteristic, status
                )
                .into(),
            ))
        }
    }

    pub fn get_connection_parameters(&self) -> Result<crate::api::ConnectionParameters> {
        let winrt_error = |e| Error::Other(format!("{:?}", e).into());
        let params = self.device.GetConnectionParameters().map_err(winrt_error)?;
        // ConnectionInterval is in units of 1.25ms, convert to microseconds
        let interval_us = (params.ConnectionInterval().map_err(winrt_error)? as u32) * 1250;
        let latency = params.ConnectionLatency().map_err(winrt_error)?;
        // LinkTimeout is in units of 10ms, convert to microseconds
        let supervision_timeout_us = (params.LinkTimeout().map_err(winrt_error)? as u32) * 10_000;
        Ok(crate::api::ConnectionParameters {
            interval_us,
            latency,
            supervision_timeout_us,
        })
    }

    pub fn request_connection_parameters(
        &mut self,
        preset: crate::api::ConnectionParameterPreset,
    ) -> Result<()> {
        let winrt_error = |e| Error::Other(format!("{:?}", e).into());
        let params = match preset {
            crate::api::ConnectionParameterPreset::Balanced => {
                BluetoothLEPreferredConnectionParameters::Balanced()
            }
            crate::api::ConnectionParameterPreset::ThroughputOptimized => {
                BluetoothLEPreferredConnectionParameters::ThroughputOptimized()
            }
            crate::api::ConnectionParameterPreset::PowerOptimized => {
                BluetoothLEPreferredConnectionParameters::PowerOptimized()
            }
        }
        .map_err(winrt_error)?;
        let result = self
            .device
            .RequestPreferredConnectionParameters(&params)
            .map_err(winrt_error)?;
        let status = result.Status().map_err(winrt_error)?;
        // BluetoothLEPreferredConnectionParametersRequestStatus:
        //   Unspecified = 0, Success = 1, DeviceNotAvailable = 2, AccessDenied = 3
        match status.0 {
            1 => {
                if let Some(previous) = self.preferred_parameters_request.replace(result) {
                    let _ = previous.Close();
                }
                Ok(())
            }
            2 | 3 => Err(Error::NotSupported(format!(
                "request_connection_parameters not supported (status {:?})",
                status
            ))),
            _ => Err(Error::Other(
                format!(
                    "RequestPreferredConnectionParameters failed with status {:?}",
                    status
                )
                .into(),
            )),
        }
    }

    pub async fn discover_services(&mut self) -> Result<&[GattDeviceService]> {
        let winrt_error = |e| Error::Other(format!("{:?}", e).into());
        let service_result = self.get_gatt_services(BluetoothCacheMode::Cached).await?;
        let status = service_result.Status().map_err(winrt_error)?;
        utils::to_error(status)?;
        {
            // We need to convert the IVectorView to a Vec, because IVectorView is not Send and so
            // can't be help past the await point below.
            let services: Vec<_> = service_result
                .Services()
                .map_err(winrt_error)?
                .into_iter()
                .collect();
            self.services = services;
            debug!("services {:?}", self.services.len());
        }
        Ok(self.services.as_slice())
    }
}

impl Drop for BLEDevice {
    fn drop(&mut self) {
        if let Some(request) = self.preferred_parameters_request.take() {
            let _ = request.Close();
        }
        let result = self
            .gatt_session
            .RemoveMaxPduSizeChanged(self.pdu_change_token);
        if let Err(err) = result {
            debug!("Drop: remove_max_pdu_size_changed {:?}", err);
        }

        let result = self
            .device
            .RemoveConnectionStatusChanged(self.connection_token);
        if let Err(err) = result {
            debug!("Drop:remove_connection_status_changed {:?}", err);
        }

        self.services.iter().for_each(|service| {
            debug!("Closing GATT service {:?}", service.Uuid());
            if let Err(err) = service.Close() {
                debug!("Drop:remove_gatt_Service {:?}", err);
            }
        });

        debug!("Closing BluetoothLEDevice");
        let result = self.device.Close();
        if let Err(err) = result {
            debug!("Drop:close {:?}", err);
        }
    }
}
