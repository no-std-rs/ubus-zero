import {
  checks, Delivery, jobs, operation, packages, RegistryPublishRequest,
  release, releases, repo, workflow,
} from "runnerless/v1";

const program = workflow()
  .titlePolicy()
  .use(release.please())
  .codexReview()
  .on("crate-publishing", ["workflow_run", "runnerless_completion"], publishCrates);

export function configure(): void { program.configure(); }
export function run(): void { program.run(); }

function publishCrates(d: Delivery): void {
  if (d.isCompletion()) {
    const job = jobs.find("publish-ubus-zero");
    if (job.found) checks.report("crates-ubus-zero", job.succeeded(), "crates.io publication: " + job.describe());
    return;
  }
  // A completed main build can recover a delayed push delivery. Reuse the
  // recipe's operation refs so its completion handler reports the outcome.
  if (d.workflowRunSucceeded(".github/workflows/ci.yml") && d.isDefaultBranch()) {
    const finalize = releases.finalize(operation("release-finalize"));
    releases.propose(operation("release-propose").after(finalize));
    return;
  }
  if (!d.is("workflow_run") || d.action != "completed"
    || d.workflowPath != ".github/workflows/publish-release.yml") return;
  if (d.conclusion != "success") {
    checks.report("Crate publishing trigger", false, "The release-asset workflow did not succeed.");
    return;
  }
  const tag = d.headRef;
  if (!tag.startsWith("ubus-zero-v")) {
    checks.report("Crate publishing trigger", false, "The release-asset workflow did not run on a ubus-zero release tag.");
    return;
  }
  // Runnerless pins "head" to workflow_run.head_sha, not the current main tip.
  const version = repo.readText("version.txt", "head").trim();
  if (tag != "ubus-zero-v" + version) {
    checks.report("Crate publishing trigger", false, "The workflow tag does not match version.txt at its pinned revision.");
    return;
  }
  if (!packages.releasePublished(tag, version)) {
    checks.report("Crate publishing trigger", false, "No stable published release matches the workflow tag and commit.");
    return;
  }
  const request = new RegistryPublishRequest(tag, version)
    .add("ubus-zero", "ubus-zero-" + version + ".cargo-upload");
  // Keep retries of the initial library-only release valid. Package selection
  // comes from the completed workflow's immutable revision.
  if (repo.readText("crates/ubusd/Cargo.toml", "head").includes('name = "ubusd"')) {
    request.add("ubusd", "ubusd-" + version + ".cargo-upload")
      .add("ubus-client", "ubus-client-" + version + ".cargo-upload");
  }
  packages.crates(operation("publish-ubus-zero"), request);
  checks.report("Crate publishing trigger", true,
    "Publication requested for " + tag + ". See crates-ubus-zero for the registry outcome.");
}
