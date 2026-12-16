// Registers the parity loader hooks. Use with: node --import ./scripts/parity/register.mjs ...
import { register } from "node:module";
import { pathToFileURL } from "node:url";
register(pathToFileURL("./scripts/parity/loader.mjs").href, pathToFileURL("./"));
