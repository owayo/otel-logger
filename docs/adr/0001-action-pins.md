# 0001. Pin GitHub Actions to commits

**Accepted**

The release jobs collect six archives from Linux, macOS and Windows builds. The upload job stores each archive as-is and the download job must preserve the Windows ZIP file. Changes to either action can change the release contents.

External actions use a full commit SHA with the release version in a comment. A major tag would pick up patches automatically, but moving that tag changes the code executed by a rerun of the same workflow. Pinning makes each update a reviewable diff and requires us to track patches.

Check the artifact count and filenames when updating either action. Revisit the archive checks when the target matrix or packaging format changes.
