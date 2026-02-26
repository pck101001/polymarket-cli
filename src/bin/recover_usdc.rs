//! Recovery tool for funds stuck at Polymarket's EIP-1167 proxy address.
//!
//! When the CLI incorrectly used derive_proxy_wallet() instead of
//! derive_safe_wallet(), users were shown a wrong proxy address and may
//! have deposited funds there. This tool recovers those funds.
//!
//! Usage:
//!   # Recover all known tokens (Native USDC + USDC.e) in one transaction:
//!   PRIVATE_KEY=0x... cargo run --release --bin recover_usdc
//!
//!   # Recover a specific ERC20 token:
//!   PRIVATE_KEY=0x... cargo run --release --bin recover_usdc -- --token 0x3c499c542cEF5E3811e1192ce70d8cC03d5c3359
//!
//!   # Recover native POL:
//!   PRIVATE_KEY=0x... cargo run --release --bin recover_usdc -- --native
//!
//! What this does (atomically in one transaction):
//!   1. Calls proxy() on the Polymarket ProxyWalletFactory
//!   2. Factory deploys the EIP-1167 minimal proxy at the CREATE2 address
//!      (skipped if already deployed)
//!   3. Factory routes transfer calls through the proxy
//!   4. Funds move from the proxy address back to your EOA

use std::str::FromStr;

use alloy::primitives::{Address, Bytes, U256, address, hex, keccak256};
use alloy::sol;
use alloy::sol_types::SolCall;
use anyhow::{Context, Result};

const RPC_URL: &str = "https://polygon.drpc.org";

const PROXY_FACTORY: Address = address!("0xaB45c5A4B0c941a2F231C04C3f49182e1A254052");

const PROXY_INIT_CODE_HASH: [u8; 32] =
    hex!("d21df8dc65880a8606f09fe0ce3df9b8869287ab0b058be05aa9e8af6330a00b");

/// Well-known tokens on Polygon that users are likely to have deposited.
const KNOWN_TOKENS: &[(&str, Address, u8)] = &[
    (
        "USDC (Native)",
        address!("0x3c499c542cEF5E3811e1192ce70d8cC03d5c3359"),
        6,
    ),
    (
        "USDC.e (Bridged)",
        address!("0x2791Bca1f2de4661ED88A30C99A7a9449Aa84174"),
        6,
    ),
];

sol! {
    #[sol(rpc)]
    interface IERC20 {
        function balanceOf(address account) external view returns (uint256);
        function transfer(address to, uint256 amount) external returns (bool);
        function symbol() external view returns (string);
        function decimals() external view returns (uint8);
    }

    #[sol(rpc)]
    interface IProxyWalletFactory {
        struct ProxyCall {
            uint8 typeCode;    // 0=INVALID, 1=CALL, 2=DELEGATECALL
            address to;
            uint256 value;
            bytes data;
        }
        function proxy(ProxyCall[] calls) external payable returns (bytes[]);
    }
}

struct TokenToRecover {
    name: String,
    address: Address,
    decimals: u8,
    balance: U256,
}

fn format_token_amount(raw: U256, decimals: u8) -> String {
    let divisor = 10u64.pow(decimals as u32);
    let whole = raw / U256::from(divisor);
    let frac = (raw % U256::from(divisor)).to::<u64>();
    let width = decimals as usize;
    format!("{}.{:0>width$}", whole, frac)
}

fn parse_args() -> (Vec<Address>, bool) {
    let args: Vec<String> = std::env::args().collect();
    let mut custom_tokens = Vec::new();
    let mut recover_native = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--token" => {
                i += 1;
                if i < args.len() {
                    if let Ok(addr) = Address::from_str(&args[i]) {
                        custom_tokens.push(addr);
                    } else {
                        eprintln!("Warning: invalid token address '{}', skipping", args[i]);
                    }
                }
            }
            "--native" => {
                recover_native = true;
            }
            "--help" | "-h" => {
                println!("Usage: PRIVATE_KEY=0x... recover_usdc [OPTIONS]");
                println!();
                println!("Options:");
                println!("  --token <address>   Recover a specific ERC20 token (can be repeated)");
                println!("  --native            Also recover native POL");
                println!("  -h, --help          Show this help");
                println!();
                println!("Without options, scans for Native USDC and USDC.e automatically.");
                std::process::exit(0);
            }
            _ => {
                eprintln!("Unknown argument: {}", args[i]);
                std::process::exit(1);
            }
        }
        i += 1;
    }
    (custom_tokens, recover_native)
}

#[tokio::main]
async fn main() -> Result<()> {
    let (custom_tokens, recover_native) = parse_args();

    // --- Read private key from env ---
    let pk = std::env::var("PRIVATE_KEY")
        .context("Set PRIVATE_KEY env var (hex, with or without 0x prefix)")?;
    let pk = if pk.starts_with("0x") || pk.starts_with("0X") {
        pk
    } else {
        format!("0x{pk}")
    };

    let signer =
        alloy::signers::local::LocalSigner::from_str(&pk).context("Invalid private key")?;
    let eoa = alloy::signers::Signer::address(&signer);
    println!("[1] EOA address: {eoa}");

    // --- Connect to Polygon with wallet ---
    let provider = alloy::providers::ProviderBuilder::new()
        .wallet(alloy::signers::Signer::with_chain_id(signer, Some(137)))
        .connect(RPC_URL)
        .await
        .context("Failed to connect to Polygon RPC")?;
    println!("[2] Connected to Polygon RPC");

    // --- Check EOA POL balance for gas ---
    use alloy::providers::Provider;
    let pol_balance = provider.get_balance(eoa).await?;
    let pol_display = format_token_amount(pol_balance, 18);
    println!("    POL balance: {pol_display} POL");
    if pol_balance == U256::ZERO {
        anyhow::bail!("No POL for gas. Send some POL to {eoa} first.");
    }

    // --- Derive the EIP-1167 proxy address ---
    let salt = keccak256(eoa);
    let init_hash = alloy::primitives::B256::from(PROXY_INIT_CODE_HASH);
    let proxy_addr = PROXY_FACTORY.create2(salt, init_hash);
    println!("[3] EIP-1167 proxy address: {proxy_addr}");

    // --- Scan for token balances ---
    println!("[4] Scanning for recoverable funds...");

    let mut recoverable: Vec<TokenToRecover> = Vec::new();

    // Check known tokens or custom tokens
    let tokens_to_check: Vec<(&str, Address, u8)> = if custom_tokens.is_empty() {
        KNOWN_TOKENS.to_vec()
    } else {
        let mut list = Vec::new();
        for addr in &custom_tokens {
            let erc20 = IERC20::new(*addr, provider.clone());
            let symbol = erc20.symbol().call().await.unwrap_or_default();
            let decimals = erc20.decimals().call().await.unwrap_or(18);
            let name = if symbol.is_empty() {
                format!("Token {}", addr)
            } else {
                symbol
            };
            // Leak the string to get a &'static str for the tuple
            // (fine for a short-lived CLI tool)
            list.push((leak_string(name), *addr, decimals));
        }
        list
    };

    for (name, token_addr, decimals) in &tokens_to_check {
        let erc20 = IERC20::new(*token_addr, provider.clone());
        match erc20.balanceOf(proxy_addr).call().await {
            Ok(balance) if balance > U256::ZERO => {
                let display = format_token_amount(balance, *decimals);
                println!("    {name}: {display} ({balance} raw)");
                recoverable.push(TokenToRecover {
                    name: name.to_string(),
                    address: *token_addr,
                    decimals: *decimals,
                    balance,
                });
            }
            Ok(_) => {
                println!("    {name}: 0 (skip)");
            }
            Err(e) => {
                println!("    {name}: query failed ({e}), skipping");
            }
        }
    }

    // Check native POL balance at proxy
    let native_balance = provider.get_balance(proxy_addr).await?;
    if native_balance > U256::ZERO {
        let display = format_token_amount(native_balance, 18);
        println!("    Native POL: {display}");
        if recover_native {
            println!("    (will recover via --native flag)");
        } else {
            println!("    (use --native flag to also recover POL)");
        }
    }

    if recoverable.is_empty() && !(recover_native && native_balance > U256::ZERO) {
        println!();
        println!("No funds to recover.");
        return Ok(());
    }

    // --- Build ProxyCall array (one call per token) ---
    let mut proxy_calls: Vec<IProxyWalletFactory::ProxyCall> = Vec::new();

    for token in &recoverable {
        let transfer_data = IERC20::transferCall {
            to: eoa,
            amount: token.balance,
        }
        .abi_encode();

        proxy_calls.push(IProxyWalletFactory::ProxyCall {
            typeCode: 1, // CALL
            to: token.address,
            value: U256::ZERO,
            data: Bytes::from(transfer_data),
        });
    }

    // Native POL recovery: send via a zero-data CALL with value
    if recover_native && native_balance > U256::ZERO {
        proxy_calls.push(IProxyWalletFactory::ProxyCall {
            typeCode: 1, // CALL
            to: eoa,
            value: native_balance,
            data: Bytes::new(),
        });
    }

    // --- Create factory contract instance ---
    let factory = IProxyWalletFactory::new(PROXY_FACTORY, provider.clone());

    // --- Estimate gas ---
    let gas_estimate = factory
        .proxy(proxy_calls.clone())
        .estimate_gas()
        .await
        .context("Gas estimation failed - the transaction may revert")?;
    println!("[5] Estimated gas: {gas_estimate}");

    // --- Confirm with user ---
    println!();
    println!("  ┌──────────────────────────────────────────┐");
    println!("  │         RECOVERY TRANSACTION              │");
    println!("  ├──────────────────────────────────────────┤");
    println!("  │ From:   {eoa}");
    println!("  │ To:     {PROXY_FACTORY}");
    println!("  │ Action: Deploy proxy (if needed) + transfer funds");
    for token in &recoverable {
        let display = format_token_amount(token.balance, token.decimals);
        println!("  │         {}: {display}", token.name);
    }
    if recover_native && native_balance > U256::ZERO {
        let display = format_token_amount(native_balance, 18);
        println!("  │         Native POL: {display}");
    }
    println!("  │ Gas:    ~{gas_estimate} units");
    println!("  └──────────────────────────────────────────┘");
    println!();
    print!("Send transaction? [y/N] ");
    use std::io::{BufRead, Write};
    std::io::stdout().flush()?;
    let mut input = String::new();
    std::io::stdin().lock().read_line(&mut input)?;
    if !matches!(input.trim().to_lowercase().as_str(), "y" | "yes") {
        println!("Aborted.");
        return Ok(());
    }

    // --- Send transaction ---
    println!("[6] Sending transaction...");
    let tx_hash = factory
        .proxy(proxy_calls)
        .send()
        .await
        .context("Failed to send recovery transaction")?
        .watch()
        .await
        .context("Failed to confirm transaction")?;

    println!();
    println!("SUCCESS! Funds recovered to {eoa}");
    println!("Tx: https://polygonscan.com/tx/{tx_hash}");

    Ok(())
}

fn leak_string(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}
