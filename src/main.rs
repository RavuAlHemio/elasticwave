mod config;
mod elastic;
mod token_auth_client;
mod wave_suite;


use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use tokio::sync::RwLock;
use tokio::time::sleep;
use tracing::{debug, error, info};

use crate::config::{CONFIG, Config};
use crate::elastic::{AuthInfo, DocumentToUpsert, ElasticClient};
use crate::token_auth_client::TokenAuthClient;
use crate::wave_suite::WaveSuiteClient;


#[derive(Parser)]
struct Opts {
    #[arg(short, long, default_value = "config.toml")]
    pub config_path: PathBuf,

    #[arg(short, long)]
    pub token_pair_file: Option<PathBuf>,
}


async fn upsert_batch(el_client: &ElasticClient, index: &str, upsert_buffer: &[DocumentToUpsert<'_>]) {
    if upsert_buffer.len() == 0 {
        // boring
        return;
    }

    // try upserting as batch
    if let Err(e) = el_client.upsert_multiple_documents(index, upsert_buffer).await {
        error!("failed to upsert batch of alarms: {}", e);
        debug!("attempting individual upserts");
        for upsert in upsert_buffer {
            debug!("upserting {}", upsert.id);
            let upsert_res = el_client.upsert_document(
                index,
                &*upsert.id,
                upsert.value.clone().into_owned(),
            ).await;
            if let Err(e) = upsert_res {
                error!(
                    "failed to upsert alarm {:?} in alarm info index {:?}: {}",
                    upsert.id, index, e,
                );
            }
        }
    }
}


async fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let opts = Opts::parse();

    let config_string = std::fs::read_to_string(&opts.config_path)
        .expect("failed to read config file");
    let mut config: Config = toml::from_str(&config_string)
        .expect("failed to parse config file");

    // ensure config is valid
    if config.elastic_wave.batch_size == 0 {
        // well this certainly isn't
        config.elastic_wave.batch_size = 1;
    }

    // set up WaveSuite client
    let ws_custom_certs = config.wave_suite.custom_trusted_certificates()
        .expect("failed to read file of WaveSuite custom trusted certificates");
    let ws_auth_client = TokenAuthClient::new(
        config.wave_suite.auth_url(),
        config.wave_suite.logout_url(),
        config.wave_suite.username.clone(),
        config.wave_suite.password.clone(),
        ws_custom_certs.as_ref().map(|cc| cc.as_slice()),
        config.wave_suite.trust_system_certificate_authorities,
    );
    let wave_suite_client = WaveSuiteClient::new(ws_auth_client, config.wave_suite.fault_management_base_url());

    // set up Elastic client
    let el_custom_certs = config.elastic.custom_trusted_certificates()
        .expect("failed to read file of custom trusted certificates");
    let el_client = ElasticClient::new(
        config.elastic.base_url.clone(),
        AuthInfo::Basic {
            username: config.elastic.username.clone(),
            password: config.elastic.password.clone(),
        },
        el_custom_certs.as_ref().map(|cc| cc.as_slice()),
        config.elastic.trust_system_certificate_authorities,
    );

    CONFIG
        .set(RwLock::new(config))
        .expect("CONFIG already set?!");

    loop {
        info!("fetching active alarm IDs");
        let config_copy = {
            let config_guard = CONFIG
                .get().expect("CONFIG not set?!")
                .read().await;
            config_guard.clone()
        };
        let alarm_ids = wave_suite_client.get_live_alarm_ids(Some(0))
            .await.expect("failed to get alarms");

        if let Some(tpf) = opts.token_pair_file.as_ref() {
            // store token pair
            if let Some(token_pair) = wave_suite_client.token_pair().await {
                let token_pair_string = serde_json::to_string_pretty(&token_pair)
                    .expect("failed to serialize token pair");
                std::fs::write(tpf, &token_pair_string)
                    .expect("failed to write out token pair");
            }
        }

        // upsert each alarm's info into an Elastic document
        info!("fetching alarm details");
        let mut upsert_buffer = Vec::with_capacity(config_copy.elastic_wave.batch_size);
        for alarm_id in &alarm_ids {
            let alarm = wave_suite_client.get_alarm_by_id(alarm_id)
                .await.expect("failed to get alarm");
            let alarm_json = serde_json::to_value(&alarm.data)
                .expect("failed to serialize alarm to JSON");
            upsert_buffer.push(DocumentToUpsert::new_owned(alarm_id.clone(), alarm_json));

            if upsert_buffer.len() >= config_copy.elastic_wave.batch_size {
                upsert_batch(
                    &el_client,
                    &config_copy.elastic.alarm_info_index,
                    &upsert_buffer
                ).await;
                upsert_buffer.clear();
            }
        }

        upsert_batch(
            &el_client,
            &config_copy.elastic.alarm_info_index,
            &upsert_buffer
        ).await;

        // update set of active alarms
        let active_alarms_elastic_res = el_client
            .get_all_document_ids(&config_copy.elastic.active_alarms_index, "fdn").await;
        match active_alarms_elastic_res {
            Ok(active_alarms_elastic) => {
                let elastic_set: HashSet<String> = active_alarms_elastic
                    .iter()
                    .cloned()
                    .collect();
                let wave_suite_set: HashSet<String> = alarm_ids
                    .iter()
                    .cloned()
                    .collect();
                let delete_us = elastic_set.difference(&wave_suite_set);
                let add_us = wave_suite_set.difference(&elastic_set);

                info!("remove alarms that are no longer active from the active list");
                for delete_me in delete_us {
                    debug!("removing {:?} from active alarms", delete_me);
                    let delete_res = el_client.delete_document(
                        &config_copy.elastic.active_alarms_index,
                        delete_me,
                    ).await;
                    if let Err(e) = delete_res {
                        error!("failed to remove {:?} from active alarms: {}", delete_me, e);
                    }
                }

                info!("adding alarms that are newly active to the active list");
                for add_me in add_us {
                    debug!("adding {:?} to active alarms", add_me);
                    let add_res = el_client.upsert_document(
                        &config_copy.elastic.active_alarms_index,
                        add_me,
                        serde_json::json!({}),
                    ).await;
                    if let Err(e) = add_res {
                        error!("failed to add {:?} to active alarms: {}", add_me, e);
                    }
                }
            },
            Err(e) => {
                error!("failed to obtain all active alarms: {}", e);
            },
        }

        // sleepy eepy
        info!("slumber");
        sleep(Duration::from_secs(config_copy.elastic_wave.query_interval_s)).await;
    }
}

#[tokio::main]
async fn main() {
    run().await
}
