// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

import { defineConfig } from "vite-plus";

export default defineConfig({
	fmt: { useTabs: true, ignorePatterns: ["node_modules/**"] },
	lint: {
		ignorePatterns: ["node_modules/**"],
		options: { typeAware: true, typeCheck: true },
	},
});
