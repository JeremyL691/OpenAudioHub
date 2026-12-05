import { expect, test } from "@playwright/test";
import { baseURL, clientHeaders, fakeAiBaseUrl, newUserContext } from "../helpers/api";

test("an existing provider can fetch without changing the default until a model is selected", async ({ browser }) => {
    const api = await newUserContext("settings-ui-provider-models");
    try {
        await api.put("/api/settings/user", { data: { onboardingCompleted: true } });
        const created = await api.post("/api/settings/ai/providers", { data: {
            provider: "OpenAI", apiKey: "test-key", baseUrl: fakeAiBaseUrl,
            isDefaultEnhancement: true,
        } });
        expect(created.status()).toBe(200);
        const context = await browser.newContext({ baseURL, locale: "en-US", extraHTTPHeaders: clientHeaders(), storageState: await api.storageState() });
        try {
            const page = await context.newPage();
            await page.goto("/settings/providers");
            const column = page.getByTestId("provider-column-enhancement");
            await column.getByRole("button", { name: "Edit provider" }).click();
            const dialog = page.getByRole("dialog");
            await dialog.getByRole("button", { name: "Fetch latest models" }).click();
            await expect(dialog.getByText("Models found: 1.")).toBeVisible();
            await dialog.getByRole("button", { name: "Update Provider" }).click();
            await expect(dialog).not.toBeVisible();
            const saved = await api.get("/api/settings/ai/providers");
            expect(await saved.json()).toMatchObject({
                providers: [{ defaultModel: null, enhancementModel: null, enhancementModels: [] }],
            });
            await page.reload();
            await column.getByRole("button", { name: "Edit provider" }).click();
            await dialog.getByRole("button", { name: "Fetch latest models" }).click();
            await expect(dialog.getByText("Models found: 1.")).toBeVisible();
            await dialog.getByRole("combobox", { name: "Default Model" }).click();
            await expect(page.getByRole("option", { name: "gpt-4o-mini" })).toBeVisible();
            await page.getByRole("option", { name: "fake-chat-1" }).click();
            await dialog.getByRole("button", { name: "Update Provider" }).click();
            await expect(dialog).not.toBeVisible();
            const updated = await api.get("/api/settings/ai/providers");
            expect(await updated.json()).toMatchObject({
                providers: [{ enhancementModel: "fake-chat-1", enhancementModels: ["fake-chat-1"] }],
            });
        } finally {
            await context.close();
        }
    } finally {
        await api.dispose();
    }
});

test("summary settings save custom prompts through user settings", async ({ browser }) => {
    const api = await newUserContext("settings-ui-prompts");
    try {
        await api.put("/api/settings/user", { data: { onboardingCompleted: true } });
        const context = await browser.newContext({ baseURL, extraHTTPHeaders: clientHeaders(), storageState: await api.storageState() });
        try {
            const page = await context.newPage();
            await page.goto("/settings/summary");
            await page.getByRole("button", { name: "Add Custom Prompt" }).click();
            await page.getByTestId("custom-summary-prompt-name").fill("Settings UI prompt");
            await page.getByTestId("custom-summary-prompt-text").fill("Summarize this transcript: {transcription}");
            await page.getByRole("button", { name: "Create", exact: true }).click();
            await expect(page.getByText("Settings UI prompt")).toBeVisible();
            await expect
                .poll(async () => {
                    const userSettings = await (await api.get("/api/settings/user")).json();
                    const prompts: { name: string }[] = userSettings.summaryPrompt?.customPrompts ?? [];
                    return prompts.some((prompt) => prompt.name === "Settings UI prompt");
                })
                .toBe(true);
        } finally {
            await context.close();
        }
    } finally {
        await api.dispose();
    }
});
