# Beta development branches

Open feature and fix pull requests against `staging`. An organization developer reviews the final changes. For a release, create a `release/*` branch at the exact reviewed staging commit and open a pull request to `main`. Make candidate fixes through staging first. Use a merge commit on promotion so that the tested commit remains reachable. Create a `hotfix/*` branch from the affected beta, bring in the current main tip, test the correction, then open a reviewed promotion and bring the fix back to staging.

The beta branch policy check verifies the source repository, branch and history. Native branch rules enforce approvals, invalidate stale reviews and protect history. A workflow by itself cannot prevent direct pushes. After the first staging run, a maintainer should verify the required checks on both branches and inspect the effective rules before promotion. For a recovery, revert the offending commit through the same review path and rerun checks. Keep published tags immutable.

The product candidate is built in poimen-dist from exact core, Lowmem and app revisions. A component version or successful standalone build does not certify the combined product.

For a product component promotion, add a line reading `Product candidate: <full distribution SHA>` to the PR body. The latest trusted installed status on the component SHA must identify that same distribution revision. A successful run against another tuple cannot satisfy the promotion. Distribution promotions use their own head SHA.
