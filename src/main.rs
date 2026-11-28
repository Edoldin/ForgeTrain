use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{fs, path::{Path, PathBuf}, process::{Command, Stdio}};

#[derive(Parser)]
#[command(name="forgetrain", version, about="Autonomous software engineering pipeline")]
struct Cli { #[command(subcommand)] command: Commands }
#[derive(Subcommand)]
enum Commands {
    /// Initialize ForgeTrain in the current repository
    Init,
    /// Manage development tasks
    Task { #[command(subcommand)] command: TaskCommands },
    /// Execute ready tasks (currently sequential)
    Run { #[arg(long, default_value_t=1)] limit: usize },
    /// Assemble and validate a batch of completed task branches
    Train { #[arg(long)] batch: Option<usize> },
    /// Show queue counts
    Status,
}
#[derive(Subcommand)]
enum TaskCommands {
    Add { title: String, #[arg(long, default_value="")] description: String },
    List,
    Show { id: String },
    Ready { id: String },
    Retry { id: String },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Config { project: ProjectConfig, agent: AgentConfig, validation: ValidationConfig }
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProjectConfig { target_branch: String, work_dir: String, max_parallel: usize, train_batch_size: usize }
#[derive(Debug, Clone, Serialize, Deserialize)]
struct AgentConfig { provider: String, executable: Option<String>, extra_args: Vec<String>, timeout_minutes: u64 }
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ValidationConfig { commands: Vec<String> }
impl Default for Config {
 fn default() -> Self { Self {
  project: ProjectConfig { target_branch:"main".into(), work_dir:".forgetrain/worktrees".into(), max_parallel:2, train_batch_size:3 },
  agent:AgentConfig { provider:"claude".into(), executable:None, extra_args:vec![], timeout_minutes:60 },
  validation:ValidationConfig { commands:vec!["cargo test".into()] }
 } }
}
#[derive(Debug, Clone)]
struct Task { id:String, title:String, description:String, status:String, branch:Option<String>, workspace:Option<String>, created_at:String, updated_at:String }

fn config_path()->PathBuf {PathBuf::from("ForgeTrain.toml")}
fn db_path()->PathBuf {PathBuf::from(".forgetrain/state.sqlite3")}
fn now()->String {chrono::Utc::now().to_rfc3339()}
fn load_config()->Result<Config>{
 let p=config_path();if !p.exists(){bail!("ForgeTrain.toml missing; run 'forgetrain init'");}
 Ok(toml::from_str(&fs::read_to_string(&p).with_context(||format!("reading {}",p.display()))?)?)
}
fn db()->Result<Connection>{
 let p=db_path();if let Some(parent)=p.parent(){fs::create_dir_all(parent)?;}
 let c=Connection::open(p)?;
 c.execute_batch("PRAGMA journal_mode=WAL;
 CREATE TABLE IF NOT EXISTS tasks (
 id TEXT PRIMARY KEY, title TEXT NOT NULL, description TEXT NOT NULL DEFAULT '',
 status TEXT NOT NULL DEFAULT 'backlog', branch TEXT, workspace TEXT,
 created_at TEXT NOT NULL, updated_at TEXT NOT NULL, validation_log TEXT
 );
 CREATE TABLE IF NOT EXISTS events (
 id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT, event TEXT NOT NULL,
 details TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL
 );")?;
 Ok(c)
}
fn event(c:&Connection,id:Option<&str>,name:&str,details:&str)->Result<()>{
 c.execute("INSERT INTO events(task_id,event,details,created_at) VALUES(?1,?2,?3,?4)",params![id,name,details,now()])?;Ok(())
}
fn transition_allowed(from:&str,to:&str)->bool{
 matches!((from,to),("backlog","ready")|("failed","ready")|("running","ready")|("ready","running")|("running","completed")|("running","failed")|("completed","integrable"))
}
fn transition(c:&Connection,id:&str,to:&str)->Result<()>{
 let from:String=c.query_row("SELECT status FROM tasks WHERE id=?1",[id],|r|r.get(0)).optional()?.ok_or_else(||anyhow!("unknown task {id}"))?;
 if !transition_allowed(&from,to){bail!("invalid task state transition: {from} -> {to}");}
 c.execute("UPDATE tasks SET status=?2,updated_at=?3 WHERE id=?1",params![id,to,now()])?;
 event(c,Some(id),"state_change",&format!("{from} -> {to}"))?;Ok(())
}
fn fetch_tasks(c:&Connection,status:Option<&str>)->Result<Vec<Task>>{
 let sql=if status.is_some(){"SELECT id,title,description,status,branch,workspace,created_at,updated_at FROM tasks WHERE status=?1 ORDER BY created_at"}else{"SELECT id,title,description,status,branch,workspace,created_at,updated_at FROM tasks ORDER BY created_at"};
 let mut st=c.prepare(sql)?;
 let mapper=|r:&rusqlite::Row<'_>|Ok(Task{id:r.get(0)?,title:r.get(1)?,description:r.get(2)?,status:r.get(3)?,branch:r.get(4)?,workspace:r.get(5)?,created_at:r.get(6)?,updated_at:r.get(7)?});
 let rows=if let Some(s)=status{st.query_map([s],mapper)?.collect::<rusqlite::Result<Vec<_>>>()?}else{st.query_map([],mapper)?.collect::<rusqlite::Result<Vec<_>>>()?};
 Ok(rows?)
}
fn cmd(program:&str,args:&[&str],cwd:Option<&Path>)->Result<String>{
 let mut c=Command::new(program);c.args(args);if let Some(p)=cwd{c.current_dir(p);}
 let out=c.output().with_context(||format!("running {program} {:?}",args))?;
 if !out.status.success(){bail!("command {:?} failed: {}\n{}",out.status,args.join(" "),String::from_utf8_lossy(&out.stderr));}
 Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}
fn git(args:&[&str],cwd:Option<&Path>)->Result<String>{cmd("git",args,cwd)}
fn init()->Result<()>{
 if config_path().exists(){println!("ForgeTrain.toml already exists; refusing to overwrite.");return Ok(());}
 fs::write(config_path(),toml::to_string_pretty(&Config::default())?)?;
 let _=db()?;
 println!("Initialized ForgeTrain. Review ForgeTrain.toml and configure validation commands.");
 Ok(())
}
fn task_add(title:String,description:String)->Result<()>{
 let c=db()?;let id=uuid::Uuid::new_v4().to_string()[..8].to_string();let stamp=now();
 c.execute("INSERT INTO tasks(id,title,description,status,created_at,updated_at) VALUES(?1,?2,?3,'backlog',?4,?4)",params![id,title,description,stamp])?;
 event(&c,Some(&id),"created",&title)?;println!("Created task {id}: {title}");Ok(())
}
fn print_tasks(ts:Vec<Task>){
 if ts.is_empty(){println!("No tasks.");return;}
 println!("{:<10} {:<13} {:<28} TITLE","ID","STATUS","BRANCH");
 for t in ts{println!("{:<10} {:<13} {:<28} {}",t.id,t.status,t.branch.as_deref().unwrap_or("-"),t.title);}
}
fn task_show(id:&str)->Result<()>{
 let c=db()?;let t=fetch_tasks(&c,None)?.into_iter().find(|t|t.id==id).ok_or_else(||anyhow!("unknown task {id}"))?;
 println!("ID: {}\nTitle: {}\nStatus: {}\nBranch: {}\nWorkspace: {}\nCreated: {}\nUpdated: {}\n\n{}",t.id,t.title,t.status,t.branch.as_deref().unwrap_or("-"),t.workspace.as_deref().unwrap_or("-"),t.created_at,t.updated_at,t.description);Ok(())
}
fn task_list()->Result<()>{let c=db()?;print_tasks(fetch_tasks(&c,None)?);Ok(())}
fn task_ready(id:&str)->Result<()>{let c=db()?;transition(&c,id,"ready")?;println!("Task {id} marked ready.");Ok(())}
fn task_retry(id:&str)->Result<()>{task_ready(id)}
fn status()->Result<()>{
 let c=db()?;println!("ForgeTrain queue:");
 for s in ["backlog","ready","running","completed","integrable","failed"]{
  let n:i64=c.query_row("SELECT COUNT(*) FROM tasks WHERE status=?1",[s],|r|r.get(0))?;println!("  {:<13} {}",s,n);
 }Ok(())
}
fn work_path(cfg:&Config,id:&str)->PathBuf{PathBuf::from(&cfg.project.work_dir).join(id)}
fn task_prompt(t:&Task,target:&str,timeout:u64)->String{
 format!("You are an autonomous coding agent assigned task {}.\n\nTitle: {}\n\nTask details:\n{}\n\nInstructions:\n- Read repository instructions (CLAUDE.md, AGENTS.md, README) before coding.\n- Implement only this task; avoid unrelated edits.\n- Never weaken, delete, or bypass tests or validation.\n- Run relevant tests and report what you ran.\n- Commit all intended changes on this task branch.\n- Do not claim completion if blocked.\n- Do not push or merge branches.\n\nTarget branch: {}\nConfigured timeout: {} minutes (supervisor enforcement is not implemented yet).",t.id,t.title,t.description,target,timeout)
}
fn agent_run(cfg:&Config,workspace:&Path,prompt:&str)->Result<()>{
 let provider=cfg.agent.provider.to_lowercase();
 let exe=cfg.agent.executable.clone().filter(|x|!x.trim().is_empty()).unwrap_or_else(||provider.clone());
 let mut c=Command::new(exe);c.current_dir(workspace).stdout(Stdio::piped()).stderr(Stdio::piped()).args(&cfg.agent.extra_args);
 match provider.as_str(){
  "claude"=>{c.arg("-p").arg(prompt).arg("--output-format").arg("text");},
  "codex"=>{c.arg("exec").arg(prompt);},
  _=>bail!("Unknown agent provider '{provider}'. Supported: claude, codex."),
 }
 let out=c.output().with_context(||format!("starting {provider} agent"))?;
 if !out.status.success(){bail!("agent process failed ({:?}): {}",out.status,String::from_utf8_lossy(&out.stderr));}
 println!("{}",String::from_utf8_lossy(&out.stdout));Ok(())
}
fn validate(cfg:&Config,dir:&Path)->Result<()>{
 for check in &cfg.validation.commands{
  println!("Validation command: {check}");
  let s=Command::new("sh").arg("-lc").arg(check).current_dir(dir).status().with_context(||format!("launching check: {check}"))?;
  if !s.success(){bail!("validation failed: {check}");}
 }Ok(())
}
fn run_ready(limit:usize)->Result<()>{
 let cfg=load_config()?;let c=db()?;let ready=fetch_tasks(&c,Some("ready"))?;let take=ready.len().min(limit);
 if take==0{println!("No ready tasks.");return Ok(());}
 println!("Execution is sequential in this MVP. Configured parallel limit: {}",cfg.project.max_parallel);
 for t in ready.into_iter().take(take){
  println!("\n--- Task {}: {} ---",t.id,t.title);
  transition(&c,&t.id,"running")?;
  let ws=work_path(&cfg,&t.id);if let Some(p)=ws.parent(){fs::create_dir_all(p)?;}
  let branch=format!("forgetrain/task-{}",t.id);
  if ws.exists(){
   git(&["worktree","list","--porcelain"],None).context("checking existing worktree")?;
   println!("Reusing existing workspace {}",ws.display());
  }else{
   let branch_exists=!git(&["branch","--list",&branch],None)?.trim().is_empty();
   if branch_exists{git(&["worktree","add",ws.to_str().unwrap(),&branch],None)?;}
   else{git(&["worktree","add","-b",&branch,ws.to_str().unwrap(),&cfg.project.target_branch],None)?;}
  }
  c.execute("UPDATE tasks SET branch=?2,workspace=?3,updated_at=?4 WHERE id=?1",params![t.id,branch,ws.to_string_lossy(),now()])?;
  let before=git(&["rev-parse","HEAD"],Some(&ws))?;
  let result=(||{
   let p=task_prompt(&t,&cfg.project.target_branch,cfg.agent.timeout_minutes);
   agent_run(&cfg,&ws,&p)?;
   let after=git(&["rev-parse","HEAD"],Some(&ws))?;
   if before==after{bail!("Agent did not create a commit. Inspect workspace before retry.");}
   let dirty=git(&["status","--porcelain"],Some(&ws))?;
   if !dirty.is_empty(){bail!("Agent left uncommitted changes. Review worktree before retry.");}
   validate(&cfg,&ws)?;
   Ok::<(),anyhow::Error>(())
  })();
  match result{
   Ok(())=>{transition(&c,&t.id,"completed")?;println!("Task {} completed on {}",t.id,branch);}
   Err(e)=>{c.execute("UPDATE tasks SET status='failed',updated_at=?2,validation_log=?3 WHERE id=?1",params![t.id,now(),e.to_string()])?;event(&c,Some(&t.id),"failed",&format!("{e:#}"))?;eprintln!("Task {} failed: {e:#}",t.id);}
  }
 }
 Ok(())
}
fn train(batch:Option<usize>)->Result<()>{
 let cfg=load_config()?;let c=db()?;let finished=fetch_tasks(&c,Some("completed"))?;let n=batch.unwrap_or(cfg.project.train_batch_size).max(1);
 if finished.is_empty(){println!("No completed tasks awaiting integration.");return Ok(());}
 let selected:Vec<Task>=finished.into_iter().take(n).collect();let tid=uuid::Uuid::new_v4().to_string()[..8].to_string();
 let base=git(&["rev-parse",&cfg.project.target_branch],None)?;
 let ws=PathBuf::from(&cfg.project.work_dir).join(format!("train-{tid}"));if let Some(p)=ws.parent(){fs::create_dir_all(p)?;}
 let branch=format!("forgetrain/train-{tid}");git(&["worktree","add","-b",&branch,ws.to_str().unwrap(),&base],None)?;
 for t in &selected{
  let b=t.branch.as_deref().ok_or_else(||anyhow!("task {} has no branch recorded",t.id))?;
  if let Err(e)=git(&["merge","--no-ff","--no-edit",b],Some(&ws)){
   let _=git(&["merge","--abort"],Some(&ws));
   println!("Merge conflict while adding task {}: {e:#}",t.id);
   println!("Candidate preserved for investigation at {}. Target branch remains unchanged.",branch);
   event(&c,None,"train_conflict",&format!("candidate {branch}; task {}",t.id))?;return Ok(());
  }
 }
 match validate(&cfg,&ws){
  Ok(())=>{
   println!("Train checks passed: {} task(s). Candidate branch: {}",selected.len(),branch);
   println!("No push or target-branch merge was performed.");
   for t in &selected{transition(&c,&t.id,"integrable")?;}
   event(&c,None,"train_passed",&format!("candidate {branch}; {} tasks",selected.len()))?;
  },
  Err(e)=>{println!("Train validation failed: {e:#}");println!("Candidate branch preserved: {branch}. Tasks remain completed for triage.");event(&c,None,"train_failed",&format!("candidate {branch}: {e:#}"))?;}
 }
 Ok(())
}
fn main()->Result<()>{
 match Cli::parse().command{
  Commands::Init=>init()?,
  Commands::Task{command}=>match command{
   TaskCommands::Add{title,description}=>task_add(title,description)?,
   TaskCommands::List=>task_list()?,TaskCommands::Show{id}=>task_show(&id)?,
   TaskCommands::Ready{id}=>task_ready(&id)?,TaskCommands::Retry{id}=>task_retry(&id)?,
  },
  Commands::Run{limit}=>run_ready(limit)?,Commands::Train{batch}=>train(batch)?,Commands::Status=>status()?,
 }Ok(())
}
#[cfg(test)]
mod tests{
 use super::*;
 #[test]fn state_transitions_are_constrained(){
  assert!(transition_allowed("backlog","ready"));
  assert!(transition_allowed("ready","running"));
  assert!(transition_allowed("running","completed"));
  assert!(transition_allowed("running","failed"));
  assert!(transition_allowed("completed","integrable"));
  assert!(!transition_allowed("backlog","completed"));
  assert!(!transition_allowed("integrable","running"));
 }
 #[test]fn config_defaults_are_reasonable(){
  let c=Config::default();
  assert_eq!(c.project.target_branch,"main");
  assert_eq!(c.project.train_batch_size,3);
  assert_eq!(c.agent.provider,"claude");
 }
}
