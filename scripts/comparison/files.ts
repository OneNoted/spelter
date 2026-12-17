import { createHash } from "node:crypto";
import * as fs from "node:fs";
import { dirname, resolve } from "node:path";
import { localState, Resource, Stack, Stage } from "alchemy";
import { interpolate } from "alchemy/Output";
import * as Provider from "alchemy/Provider";
import * as Effect from "effect/Effect";

type File = Resource<"Example.File", { path: string, content: string }, {
  path: string, bytes: number, sha256: string,
}>;
const File = Resource<File>("Example.File");

function attrs(path: string) {
  const data = fs.readFileSync(path);
  return { path: resolve(path), bytes: data.length, sha256: createHash("sha256").update(data).digest("hex") };
}

const files = Provider.succeed(File, {
  read: ({ olds }) => Effect.sync(() => fs.existsSync(olds.path) ? attrs(olds.path) : undefined),
  reconcile: ({ news, output }) => Effect.sync(() => {
    fs.mkdirSync(dirname(news.path), { recursive: true });
    if (output && output.path !== resolve(news.path)) throw new Error("target changed");
    const temporary = news.path + ".tmp";
    fs.writeFileSync(temporary, news.content, { flag: "wx", flush: true });
    if (output) fs.renameSync(temporary, news.path);
    else { fs.linkSync(temporary, news.path); fs.unlinkSync(temporary); }
    return attrs(news.path);
  }),
  delete: ({ output }) => Effect.sync(() => fs.rmSync(output.path, { force: true })),
  list: () => Effect.succeed([]),
});

export default Stack("files", {
  providers: files,
  state: localState(),
}, Effect.gen(function* () {
  const stage = yield* Stage;
  const dir = "target/files-example/" + stage;
  const greeting = yield* File("Greeting", {
    path: dir + "/greeting.txt", content: "Hello from the " + stage + " stage.\n",
  });
  const index = yield* File("Index", {
    path: dir + "/index.txt", content: interpolate`${greeting.path} (${greeting.bytes} bytes)\n`,
  });
  return { greeting: greeting.path, index: index.path };
}));
