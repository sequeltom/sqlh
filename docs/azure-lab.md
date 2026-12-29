# The Azure lab: special checks on machines built from code

**Status: proposed 2026-12-28; step 1 approved, built (`lab/`) and run on Azure the same day (first run, §5).** Asked for by the owner with decision 113: the machines for special checks should come from Bicep or something as reproducible, not from what an earlier run left deallocated, and should grow to domains, availability groups and perhaps clusters. These are manual runs, never part of a build or a release run (that is certification, PLAN.md §4, Release certification on GitHub Actions).

## 1. Today

- `sqlh-check` holds three deallocated VMs (SQL Server 2025, a domain controller, a domain client), built by hand-run scripts in the git-ignored `artifacts/`, with a copy in the owner's vault. No one has rebuilt it from them, two of them change what the first made, and its certificate expired 2026-12-14.
- It costs about $25 a month to keep: three 127 GB Standard HDD disks (S10, $5.89 each) and two static public IPs ($0.005 an hour each).
- Not tested anywhere: read-only routing and the login hop it adds (decision 81 left it out), `-M` against a real listener, a failover, sqlh on Windows Server 2019 once AppVeyor goes, and sqlh under application control (decision 103(b)).

## 2. Shape

- **One command, one scenario at a time:** `lab/lab.ps1 up|test|down|run <scenario>`; `run` is all three, with `down` in a `finally`. Nothing outlives a run, unless `-Keep` is given to look at a failure.
- **Bicep makes the machines** (`lab/main.bicep` and a module each for the network, a VM and the storage account; a SQL Server machine is a VM with another image): what exists is readable, reviewable and the same each time. Images and sizes are parameters with pinned defaults.
- **PowerShell sets them up inside** (`lab/guest/*.ps1`: domain, join, certificate, cluster, availability group), sent through Run Command in order by `lab.ps1`. Not in Bicep, because most of these steps restart a machine and wait for it; not the DSC extension, which Azure retires on 2028-03-31. The domain promotion, offline join, exe copy and Kerberos table already work in the old scripts and move here.
- **One resource group, `sqlh-lab`, empty between runs.** Each run is a deployment stack, deleted with everything it made; `down` then fails if the group still holds anything. An empty group costs nothing.
- **Private by default:** no public IP, no RDP, and a subnet with no way out. Everything runs through Run Command, as SYSTEM. `-AllowFrom <ip>` is to open 1433 to one address for the check over a real network from the owner's PC, which `sqlh-check` serves today; not built, it comes with `domain`.
- **Files go through a storage account that lives as long as the run:** the exe, the tests and the files they read go in, the whole test log comes out. Run Command returns only its last 4 KB and would take the exe in pieces; a private subnet still reaches storage in its own region (Microsoft's default outbound access page). The account has a public endpoint, but no public access: `lab.ps1` uses its key and gives the machine a token for three hours.
- **Passwords:** the machines' own is made up by Azure for each run (`newGuid()` as the secure parameter's default), so it is never on the owner's PC, and nothing reads it. A later scenario that needs to know one makes it the same way or on the machine. No password of the owner's is involved.
- **In this public repository, so nothing private goes in:** no subscription id, address or DNS label in the files or the output.
- **Against forgetting one:** every VM turns itself off four hours after `up`, and the group has a budget, $10 a month, that mails the subscription's owner at half and at all of it.
- **It removes only what it made:** `up` and `run` refuse a group that holds anything, before making or removing anything, so machines kept with `-Keep` are safe from the next run.
- **What is tested:** this checkout, built, or with `-RunId` a release run's signed exe and tests with the files of its commit.

## 3. Scenarios

| Scenario | Machines | What it answers | When |
|---|---|---|---|
| `host2019` | 1: Windows Server 2019 with SQL Server | the process and live tests with sqlh on its oldest supported Windows Server | the driver changes (decision 113) |
| `domain` | 3: domain controller, SQL Server, client | Kerberos by full name, short name, alias and IP, against SqlClient's answers; certificates accepted and refused | the driver, sign-in, SPN or TLS code changes |
| `ag` | 4: domain controller, two SQL Servers in two subnets, client | the listener with and without `-M` (two addresses, one answering); `-K ReadOnly` routed to the secondary, with Kerberos on both hops; a failover during a CLI run and between two `sqlh mcp` calls; `info` and `activity` on each replica | the same, and any change to connecting or connection reuse |
| `appcontrol` | 1: Windows 11 | sqlh under AppLocker and WDAC (decision 103(b)) | signing or packaging changes |
| `fci` | 4: as `ag`, with a shared disk | a virtual server name that moves, and a named instance found through SQL Browser on it | once, then only if it finds something |

- `ag` matters most of the new ones: the owner's real use includes an availability group, and it covers the most untested code. It needs SQL Server's Enterprise Developer edition, since Standard's basic availability groups have no readable secondary to route to.
- `ag` already builds a Windows failover cluster underneath, so it covers most of what clustering means to a client. A failover cluster instance adds little for sqlh, so `fci` is last.
- Two subnets, as Microsoft recommends: no load balancer, and the listener has an address in each, which is what `-M` is for. A distributed network name (one subnet, a port of its own) is a possible later variant.

## 4. Cost

List prices in East US 2, 2026-12-28: a `Standard_D2as_v4` Windows VM $0.188 an hour, a 127 GB Premium SSD about $0.025 an hour. Developer editions have no SQL Server license charge.

| Scenario | An hour | A run (hours are estimates) |
|---|---|---|
| `host2019`, `appcontrol` | about $0.21 | `host2019` took 21 min: about $0.10; `appcontrol` 1 h: about $0.25 |
| `domain` | about $0.64 | 1.5 h: about $1 |
| `ag`, `fci` | about $0.85 | 2 h: about $2 |

Between runs: nothing. The subscription allows 10 cores in the region, which is five of these VMs, so one scenario runs at a time.

## 5. Steps, each on the owner's word

1. **`lab.ps1`, the Bicep files and `host2019`** (M). The smallest scenario proves building, testing and removing. Bicep's linter and the script's logic run in `check.ps1`, mocked, with no Azure sign-in. **Built 2026-12-28.** Shown so far: the templates build with no warning (Bicep 0.50.24), 14 deliberate breaks are caught by the mocked tests, the wrapper and the test runner work in real Windows PowerShell 5.1, and release run 25's files download and unpack. **First run on Azure, 2026-12-28:** `lab.ps1 run host2019 -RunId 52170086806` (release run 25's signed exe, 0.3.0-dev.25), from the owner's PC, one run, exit 0 in 21 minutes: the machine up in 3, SQL Server readied in 5, the tests in 5 (125 process tests in 155 s and 94 live tests in 107 s, as SYSTEM, NTLM over TCP), down in 7. Windows Server 2019 Datacenter, SQL Server 2019 build 15.0.4455.2. Run Command answered from the private subnet. Afterward the group held no resource and no stack, only its budget. This is the first time sqlh's tests ran on Windows Server 2019 outside AppVeyor. **Since then, not run on Azure:** a test stage also needs a passed test, not only exit 0, and `test` prints the SHA-256 of the exe and the tests it sends, to hold against a release run's logs (R102 and R100, PLAN.md §4, Release certification on GitHub Actions).
2. **`domain`** (M), from the old scripts. Accepted when its Kerberos and TLS tables match `sqlh-check`'s recorded results. **Then the owner deletes `sqlh-check`**, which ends the $25 a month.
3. **`ag`** (L).
4. **A button on GitHub** (S): a manual workflow that runs one scenario, in an environment that waits for the owner's approval, signed in to Azure without a stored secret (OIDC, as code signing is) by an identity that can touch only `sqlh-lab`. After the scenarios work from the owner's PC, since a failure is far easier to look at there.
5. **`appcontrol`** (S), then **`fci`** (M) if still wanted.

## 6. Risks

- **Time to build:** a domain took about 25 to 30 minutes by the old scripts' own estimates, an availability group more. Accepted for a manual check; ready-made images would be faster and are the kind of leftover state this replaces.
- **Restarts and waits** are where such scripts fail. Each step checks its result before the next, and `-Keep` leaves the machines for a look.
- **Images move:** a pinned image version can be withdrawn. `lab.ps1` then says so, and the pin is raised on purpose.
- **No internet from a private subnet:** nothing in a run may need a download inside a VM. Microsoft says Run Command needs port 443 to Azure's public addresses to return its results; same-region storage was enough in the first run. If that changes, the subnet needs a NAT gateway. The SQL Server images come with SQL Server; the exe and tests are sent.

## 7. Sources (read 2026-12-28)

Microsoft: [availability groups on Azure VMs](https://learn.microsoft.com/en-us/azure/azure-sql/virtual-machines/windows/availability-group-overview), [failover cluster instances](https://learn.microsoft.com/en-us/azure/azure-sql/virtual-machines/windows/failover-cluster-instance-overview), [deployment stacks](https://learn.microsoft.com/en-us/azure/azure-resource-manager/bicep/deployment-stacks), [default outbound access](https://learn.microsoft.com/en-us/azure/virtual-network/ip-services/default-outbound-access), [managed Run Command](https://learn.microsoft.com/en-us/azure/virtual-machines/windows/run-command-managed), [DSC extension](https://learn.microsoft.com/en-us/azure/virtual-machines/extensions/dsc-overview); GitHub: [OIDC in Azure](https://docs.github.com/en/actions/how-tos/secure-your-work/security-harden-deployments/oidc-in-azure). Prices from Azure's retail price API; the group's contents, quota and images read with `az`.
