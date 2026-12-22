package dropbox

import (
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"testing"

	dropboxapi "github.com/dropbox/dropbox-sdk-go-unofficial/v6/dropbox"
	"github.com/dropbox/dropbox-sdk-go-unofficial/v6/dropbox/users"
)

func TestSnippitAccountIdentity(t *testing.T) {
	for _, tt := range []struct {
		name string
		body string
		want map[string]string
	}{
		{"account", `{"account_id":"fixture-dropbox","email":"private@example.test","root_info":{".tag":"user","root_namespace_id":"fixture","home_namespace_id":"fixture"}}`,
			map[string]string{"provider": "dropbox", "account_id": "fixture-dropbox"}},
		{"missing ID", `{"email":"private@example.test","root_info":{".tag":"user","root_namespace_id":"fixture","home_namespace_id":"fixture"}}`, nil},
	} {
		t.Run(tt.name, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if r.Method != http.MethodPost || r.URL.Path != "/2/users/get_current_account" {
					t.Errorf("unexpected Dropbox account request: %s %s", r.Method, r.URL)
				}
				w.Header().Set("Content-Type", "application/json")
				_, _ = io.WriteString(w, tt.body)
			}))
			defer server.Close()
			f := &Fs{users: users.New(dropboxapi.Config{
				Client: server.Client(),
				URLGenerator: func(_, namespace, route string) string {
					return server.URL + "/2/" + namespace + "/" + route
				},
			})}
			got, err := f.UserInfo(context.Background())
			if (err != nil) != (tt.want == nil) || !reflect.DeepEqual(got, tt.want) {
				t.Fatalf("unexpected identity result: %v, %v", got, err)
			}
		})
	}
}
